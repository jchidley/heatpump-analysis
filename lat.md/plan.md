# Plan

Open items, next steps, and links to the detailed human-readable plan documents in `docs/`.

The repo-local PostgreSQL cutover plan now lives in [[tsdb-migration]] and should stay aligned with the shared platform plan in `~/git/energy-hub/lat.md/tsdb-migration.md`.

## TSDB Migration

This plan section now mirrors the same three-bucket rule as [[tsdb-migration]]: current state, actions required to complete migration, and backlog after migration.

### Current state

The repo-local PostgreSQL cutover is complete, and the shared Phase 5 shutdown on `pi5data` was completed on 2026-04-23. `heatpump-analysis` no longer blocks any part of the migration.

### Actions required to complete migration

No migration-critical actions remain.

### Backlog after migration

Use [[tsdb-migration#Post-migration backlog]] for the repo-local post-migration queue.

## Heating Controller

Follow the [heating trial operator runbook](../deploy/pilot-trial/OPERATIONS.md) and the [comfort-first heating plan](../docs/heating-plan.md). Runtime status and the ledger, not this queue, identify the current period.

### Active Work

- Prioritise replacing Aldora’s radiator to address that room’s emitter shortfall. Consider external solid-wall insulation next to reduce heat loss. Neither requires raising the whole-house heating curve or changing the DHW timers.
- No automatic preheat or tariff-based control is planned. If comparing supervised periods again, separate first-day carryover, missing coverage and explicit comfort feedback; do not treat a quiet feedback log as evidence of comfort.
- Keep deployment provenance attributable: a running process or remote source directory alone does not identify the executable. Earlier spring controller reviews and investigations are in Git.

#### Open: Elvina Overnight Comfort (Accepted Occupant Preference)

Elvina still runs too cool overnight on mild nights, but the current occupant preference is to keep the vents open and the internal door closed even if that means the room stays cold in winter.

The room still looks ventilation-dominated rather than emitter-limited, but no controller change is planned because the occupant explicitly accepts that trade-off.

## DHW Scheduling

DHW scheduling is no longer an adaptive-controller actuator path. See [[heating-control#Overnight Strategy#DHW observation and retired scheduling]] and [[domain#DHW Cylinder]].

Any future scheduler needs a new design and validation; raw `00:00` must never be written as an eBUS timer end. Current DHW scope: [`docs/dhw-plan.md`](../docs/dhw-plan.md).

### Open: Multical stale-data alerting

The `emondhw` source outage showed that DHW history can go blind for days without any local TSDB replay path to repair it.

Follow-up work: add an operational stale-data alert for `multical` freshness and decide whether the first response should be notification-only or an automated restart / reboot path on `emondhw`. The 2026-05-23 review found `multical` fresh at review time, but null eBUS storage inputs and impossible outside readings show this also needs invalid-input alerting. Cross-repo automatic recovery / gap accounting is tracked in `energy-hub`.

### Open: Transient HwcStorage zero/null during charge

Even with fresh Multical rows, the eBUS storage-temperature input can briefly become impossible during DHW charging.

The 2026-04-24 review saw z2m-hub no-crossover decisions with `HwcStorageTemp=0.0` and an adaptive-heating decision with null `hwc_storage_temp_c`. The 2026-05-23 review found **0** zero storage-temperature rows but **184** null storage rows. The model recovers once valid readings return, but controller code should classify impossible or missing storage temperatures as stale input rather than real bottom-zone evidence.

### Manual: Seasonal Eco→Normal Switch

The seasonal Eco→Normal mode change remains manual and calendar-driven.

`hmu HwcMode` is read-only from eBUS, so the switch must still be done physically on the aroTHERM controller. The normal mode threshold remains around November because it changes charges from ~0.8–1.2 kWh eco top-ups to ~2.4 kWh normal charges. No software fix is possible.

## Pico eBUS Adapter

This workstream replaces the closed-source ESP32 firmware with Rust/Embassy on a Pi Pico W. Phase 2 is still waiting on hardware/test-bench time. See [[infrastructure#eBUS Stack]] for the live stack.

Detailed plan: [`docs/pico-ebus-plan.md`](../docs/pico-ebus-plan.md)

### Next: Phase 2 - PIO UART

The next implementation step is still PIO RX + TX at 2400/8N1 on the Pico W, validated by loopback and Saleae timing checks.

Prerequisites remain: Pico W board, xyzroe eBus-TTL adapter, and Embassy + PIO setup.

## Open Questions

Empirical or hardware unknowns that still need real-world evidence before they can inform control decisions.

These were moved out of the former code-truth decisions notes because they are live unknowns rather than static architecture.

### OQ1: Aldora Comfort After Radiator Replacement

The planned fix is a larger emitter, not using Aldora as a control input. Reassess the room after the replacement only if comfort remains a problem.

### OQ2: Minimum Acceptable T1 for Morning Showers

45°C is definitely fine. 43°C might be. Needs household experiment. Determines whether a 22:00 charge to 45°C (→ ~42.9°C by morning after 0.23°C/h standby decay) is acceptable, or whether to charge to 47–48°C.

### OQ3: Overnight Coast Empirical K

Historical coast models used K=7500 versus an empirical estimate around 20,600. This is a modelling question, not a tuning input or a request for zone-off coasting in the supervised trial.

### OQ4: HwcMode (eco/normal) Writable via eBUS?

Currently read-only via `hmu HwcMode`. VWZ AI (0x76) has undecoded B512/B513 register traffic.

A grab session while toggling eco↔normal on the aroTHERM would reveal which bytes change. There may be a writable register on the VWZ AI control panel.

### OQ5: Eco/Normal Crossover Temperature

At what outside temp does total system cost (DHW COP saving from eco vs heating recovery cost from longer steal) favour normal mode? Below ~8°C the 22:00 window avoids the trade-off. More academic than practical.

### OQ6: CurrentCompressorUtil Meaning

Signed encoding wraps negative (`-57`). Not meaningful as utilisation %. For compressor state, `RunDataStatuscode` transitions are more reliable.
