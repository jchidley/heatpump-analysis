# Heating Control

V2 model-predictive controller for the Vaillant aroTHERM Plus. DHW and timer behavior are observation-only; the code does not establish live activation.

## Control Objective

Minimise whole heat-pump electricity while tracking 20.5°C in Leather by day (07:00–23:00 London) and a 20°C overnight floor. Record Aldora room temperatures and household comfort observations in both adaptive and Vaillant control periods.

Electrical kWh is the only cost function. COP is a derived intermediate, not a target — if electrical input is minimised, COP is necessarily good. Thermal energy is an output of the physics, not a goal. This principle informs overnight trajectory shape, coast/heat switching and flow-temperature selection.

## Two-Loop Architecture

VRC 700 treated as a black box. `Z1OpMode=night` (SP=19) on explicit adaptive activation eliminates Optimum Start and timer interference. Inner loop closes on `Hc1ActualFlowTempDesired` readback.

### Outer Loop

Runs every 900s ([[src/bin/adaptive-heating-mvp.rs#run_outer_cycle]]). Open-Meteo forecast + live thermal solver ([[src/thermal/display.rs#bisect_mwt_for_room]]) → target flow temp → initial curve guess via [[src/bin/adaptive-heating-mvp.rs#calculate_required_curve_for_target]].

Uses forecast temperature, solar irradiance, and humidity. `ForecastCache` refreshes every 3600s. When compressor is not actively heating, falls back to `default_delta_t_c` (4.0°C) instead of live flow-return ΔT — prevents target oscillation when flow ≈ return. At the warm low-load end, when forecast outside is within 5°C of the VRC setpoint (19°C) and required flow is ≤28.5°C, the outer loop no longer inverts the heat-curve formula because that mapping becomes ill-conditioned; it seeds the known-safe baseline curve (0.55) and suppresses inner-loop flow chasing so the 60-second loop cannot ramp to curve 4.00 for a 26–27°C target. During active heating, the outer loop also avoids ratcheting the curve back down when the model seed is below the current curve but `Hc1ActualFlowTempDesired` is still materially below `target_flow_c`; this stops the 15-minute loop from fighting the 60-second feedback loop while the VRC is still converging. During DHW or defrost, the controller clears the heating target and records `hold_busy` rather than adjusting heating.

Space-heating demand is generated from a Leather trajectory. During waking hours the target is the midband comfort setpoint (20.5°C). Overnight the target steps down to the comfort-band floor (20.0°C) — a flat hold, not a ramp. See [[heating-control#Overnight Strategy#Trajectory Logic]].

Cylinder temperature/mode and battery telemetry are read for observation and decision logging only. The previous DHW scheduler and morning-timer fallback behavior is not a current actuator path: DHW timers are fixed/observational, and the controller does not launch DHW via `HwcSFMode=load`. The former `sync_morning_dhw_timer` symbol no longer exists.

The headroom estimate is observational; it does not authorize a DHW charge.

### Inner Loop

Runs every ~60s ([[src/bin/adaptive-heating-mvp.rs#run_inner_cycle]]). Proportional feedback: `error = target_flow - Hc1ActualFlowTempDesired`, `curve += gain × error`. Converges in 1–2 ticks.

| Parameter | Value |
|---|---|
| Gain | 0.05 (halved to 0.025 below curve 0.25) |
| Deadband | 0.5°C (doubled to 1.0°C below curve 0.25) |
| Max step | 0.20 |
| Curve clamp | 0.10–4.00 |

Floor guard: halved gain + doubled deadband when `Hc1HeatCurve < 0.25` prevents hunting where 0.01 curve ≈ 0.20°C flow change.

Standby guard: when `Hc1ActualFlowTempDesired < 1.0` the inner loop skips entirely. During HP standby this register reads 0.0, which without the guard causes `error ≈ 29°C` and ramps the curve to 3+ before the next outer tick resets it.

When `target_flow_c` is `None`, the inner loop does nothing. This covers inhibited decisions and warm low-load fallback ticks where the outer loop deliberately uses the baseline curve without chasing an ill-conditioned target flow.

## Startup and Shutdown

The service starts passive and does not resume an adaptive period on its own. Recovery of an unfinished physical hand-back is not activation.

On explicit adaptive start, verify baseline and fixed DHW settings, then establish the initial heating curve, minimum flow 19°C and zone night (setpoint 19°C) with forced read-backs. Neither the trial nor its recovery may write DHW. On hand-back, verify/restore only heating curve 0.55, minimum flow 20°C and zone auto. Incomplete hand-back is not success. A missing fixed-setting reply gets one fresh forced read, but an observed mismatch is final. The complete verification sample still has to be fresh.

## Modes

The phone offers three explicit actions through the hub. A control period is not the end of a trial; see [[history-evidence#Production Heating Trial]].

- `POST /mode/heating_preview`: one read-only calculation using live telemetry; the proposed curve/feedback step and observed DHW timer opportunity are recorded separately from real decisions. It never starts a period.
- `POST /mode/heating_trial`: start supervised space heating, and record an adaptive period only after verified takeover.
- `POST /handback`: return heating to the Vaillant and record a control period after read-back. It is repeatable and never resumes heating. Use the explicit routes, not old mode buttons.
- `GET /status`: applied controller mode and pending hand-back. Physical ownership and the trial ledger are distinct; do not assign an ambiguous transfer interval to either period.
- `POST /trial/feedback`: saves a comfort observation only. Send `observation_id`, `observed_at` (RFC3339; the phone supplies device time if blank), `person` (exact Jack/Carol/Elvina/Aldora/Sterling), `room` (trimmed, 1–80 characters, no control characters), and `sensation` (`too_hot`, `too_cold`, or `ok`). The response echoes the saved fields and the separate `recorded_at`. Resend the same ID and contents for a retry; changed details under that ID return HTTP 409. The timestamp-only legacy shape records Aldora/`too_cold` with unknown room. Feedback never changes control. `ok` must be submitted explicitly; no report is not confirmation of comfort.

Invalid or stale critical inputs inhibit adjustments and invalidate the one-minute target rather than ending the trial. Genuine 0°C outdoors is valid; float32 subnormal inputs are not. A positive DHW pump or compressor indication inhibits heating; unknown status cannot authorise a write. Manual overrides and service failure must remain visible in the trial evidence.

## Overnight Strategy

The first supervised block uses the thermal solver day and night, without commanding zone-off coasting.

### Coast Mechanism

Zone-off coasting was a feature of the spring pilot, not the current supervised block. The adaptive write path must not turn off heating and then leave it off after a sensor fault. Normal Vaillant operation on control days remains timer-driven.

### Trajectory Logic

`[[src/bin/adaptive-heating-mvp.rs#overnight_target_leather]]` returns a flat overnight target at the comfort-band floor (20.0°C), not a ramp.

**Physics rationale** (lumped-capacitance optimal control): total electrical cost = ∫ Q_hp/COP(T_flow) dt. Heat-pump COP degrades with flow temperature, so higher thermal output → higher flow → worse COP. A linear ramp back-loaded the hardest temperature rise into the final hours, demanding high flow when the room’s exponential approach (τ ≈ 36 h operational) was slowest — the controller could never catch up, arriving 0.3°C below target at 07:00. Simulation (outside 9.5°C): linear ramp used 2.82 kWh; coast-then-hold-floor uses 1.86 kWh (−34%).

- **Target shape**: flat at `target_leather_c − 0.5` (comfort-band floor, 20.0°C). During waking hours, steps to midband target (20.5°C).
- **Trial boundary**: the spring coast heuristic is excluded from the first block. Minimum tuned flow is not a command to switch the zone off.
- **Hold phase**: once Leather reaches the floor, the thermal solver finds equilibrium flow — the lowest possible flow temp. This IS the electrical minimum: deeper coasting saves thermal energy but the reheat needs T_ss far above target (with τ=36h, reheating 0.5°C in 2.8h requires aiming at T_ss well above target), so the COP penalty from higher reheat flow always exceeds the thermal saving. At outside 9.5°C: hold at 20.0 costs 1.86 kWh; coast to 19.5 then reheat costs 1.96 kWh (+5%); coast to 19.3 costs 2.14 kWh (+15%). The result is even stronger at τ=36h than the original 50h analysis — faster cooling means less coast time and even higher reheat flow.
- **Waking transition**: at 07:00 the target steps from 20.0 to 20.5°C. The daytime solver handles the 0.5°C lift with the same minimum-flow logic.
- **Comparison**: record this no-zone-off policy in interpreting adaptive versus Vaillant days. Energy for the heat pump includes DHW.

### Empirical Parameters

Design parameters from the spring pilot; the coast margin below is historical. Leather τ (36h) and house HTC (261 W/K) are calibrated parameters in the thermal model (`thermal_geometry.json`), not named constants in the controller.

| Constant | Value | Rationale |
|---|---|---|
| `OVERNIGHT_COMFORT_FLOOR_OFFSET_C` | 0.5°C | Band floor = 20.0°C when target = 20.5°C |
| `OVERNIGHT_COAST_MARGIN_C` | 0.15°C | Deadband above floor before heating resumes; 0.1°C is sensor resolution, 0.15°C avoids hunting |

### 466-Night Analysis

All 466 historical nights (Oct 2024 – Apr 2026) ran at curve=0.55, SP=19, MinFlow=20. Flow temps were 24–40°C depending on outside temp — never lower. Leather dropped 0.8–1.3°C. Lower flow temps have never been tested overnight.

COP improves significantly at lower flow temps (from 1,067 heating samples):

| Outside | Flow 25–30°C | Flow 30–35°C | Flow 35–40°C |
|---|---|---|---|
| 5–8°C | COP 5.2 | COP 4.5 | COP 3.5 |
| 8–12°C | COP 5.9 | COP 5.4 | — |
| 12–18°C | COP 6.3 | COP 5.8 | — |

The historical modelling motivates lower-flow trials but is not a measured saving. Evaluate electricity together with both rooms’ comfort and matched operating conditions.

### Per-Room Comfort Implications

The controller targets Leather but all rooms are on the same circuit. Empirical τ varies 22–57h across rooms (see [[thermal-model#Empirical Room Time Constants]]), so overnight cooling rates differ.

| Room | τ (h) | Actual morning range | Occupied overnight | Status |
|---|---|---|---|---|
| aldora | 41 | 20.0–21.3°C in the spring sample | Variable shifts; do not infer | In the current trial record actual cold reports and room readings, including on Vaillant days. |
| jackcarol | 57 | not yet tracked | Yes (2 adults) | ✅ Likely fine — slowest-cooling bedroom, 2 occupants |
| elvina | 34 | **16.4–19.4°C** | Yes (child, allergies) | ⚠️ **Accepted cold room** — regularly 17°C at 07:00. Current moisture analysis says ventilation is **6.8× Aldora’s rate**. The occupant preference is to keep vents open and the internal door closed, accepting the colder winter room rather than pursuing the vent-closure intervention. |
| leather | 36 | 20.0–20.5°C | Dog (PRT, door closed) | ✅ Primary control room, held at comfort floor |
| office | 22 | not yet tracked | No | Fastest cooling but unoccupied overnight |
| bathroom | 25 | not yet tracked | No | MVHR ventilation loss, unoccupied overnight |
| front | 28 | not yet tracked | No | Unoccupied overnight |
| hall | 29 | not yet tracked | No | Stairwell, transit only |
| kitchen | 27 | not yet tracked | No | No radiator, unoccupied |

The following observations and occupant assumptions are historical (31 Mar–7 Apr), not a current all-room comfort verdict. Elvina is the only occupied bedroom with a comfort problem: it cools from ~18–20°C at bedtime to 16–17°C by morning. Current overnight moisture analysis (full proxy-network baseline, now cross-checkable against the deployed outdoor sensor) says nearly all excess UA is ventilation (ACH ≈1.0 vs model 0.51; **6.8× Aldora’s rate**), not fabric. A vent-closure intervention would likely cut UA 32→17 W/K (+3°C overnight), but that is no longer the operational plan: the occupant wants vents open, the internal door closed, and accepts the colder room in winter. Leather emonth2 humidity confirms low ventilation (dog + closed door → ΔAH 0.39 g/m³, consistent with ACH ~0.6). Aldora is the opposite — sealed and warm overnight but with a mould risk from inadequate ventilation.

### DHW observation and retired scheduling

The former DHW scheduler and timer writes were removed from the controller.

Cosy/overnight battery gates, volume triggers and T1 prediction no longer drive it. Headroom is logged as an observation, not a charge decision; no controller DHW activation or timer maintenance is claimed. The latest DHW volume query still treats the newest row as authoritative, including NULL or invalid values, rather than reviving an older reading. Historical scheduling details remain in git history.

Imported tariff windows ending at `00:00` are normalized to `23:59` for same-day runtime matching. For any future timer writer, eBUS end-of-day encoding must be `-:-`, not raw `00:00`; no current controller timer writer implements this conversion.

## Pilot History

Durable design lessons from V1 and V2 deployment. Historical detail can be recovered from git history when needed.

- **V1 bang-bang rejected**: ±0.10 curve every 15 min ping-ponged 0.55→0.10→1.00. Leather τ=36h means 15-min adjustments are noise.
- **EMA learning rejected**: `room_offset` EMA ran away overnight (learned cooling as model error, suppressed preheat). Static calibration only.
- **Curve 0.10 ≠ off**: HP still cycled at curve 0.10 due to MinFlowTemp=20 floor. Led to Z1OpMode=off for genuine coast.
- **τ settled at 36h**: initial 15h was too fast, 50h too slow. Operational overnight τ from 8 cooling segments.
- **Sawtooth flag false alarm**: `daytime_model` ↔ `hold` alternations during DHW charges, not real curve oscillation.
- **Inner loop standby guard**: `Hc1ActualFlowTempDesired=0.0` during HP standby causes runaway error. `fd < 1.0` guard skips inner loop.
- **DHW guard history**: an older model skipped calculations during DHW; current control holds instead of adjusting heating during DHW.
- **DHW timer dedup history**: failures once suppressed retries; the controller timer-writing and dedup paths have since been removed.
- **Coast-then-hold beats ramp**: linear ramp back-loaded the hardest rise into final hours. Flat comfort-floor hold uses −34% electrical at 9.5°C outside.
- **Outer loop must not fight inner loop**: outer resets during active convergence forced the inner loop to relearn. Fix: defer downward outer-loop resets while flow still lags target.
- **Headroom during Cosy**: derivation must use current SoC only because Tesla controls charging; metadata should make that basis explicit. The current controller does not schedule DHW. Lesson: verify MQTT topics arrive after energy-hub changes.
- **T1 standby decay**: 47 segments → P75 = 0.23°C/h. Naive hourly averages gave 0.12 (spanned charge events, unreliable).

## Writable eBUS Registers

The controller writes to a small set of VRC 700 registers via ebusd TCP.

| Register | Purpose |
|---|---|
| `Hc1HeatCurve` | Primary control lever (0.10–4.00, IEEE 754 float) |
| `Z1OpMode` | 0=off, 1=auto, 2=day, 3=night |
| `Hc1MinFlowTempDesired` | Flow temp floor (19 during operation, 20 on restore) |
| `HwcSFMode` | No current DHW actuation; DHW observations only |
| `HwcTimer_<Weekday>` | Fixed/observation-only; no controller timer scheduling |

Future: `SetModeOverride` to HMU bypasses VRC 700. Message format decoded (D1C encoding). Requires outpacing the 700's 30-second writes.

## Key Files

Source, config, and deployment files for the adaptive heating controller.

| File | Purpose |
|---|---|
| `src/bin/adaptive-heating-mvp.rs` | Controller binary |
| `model/adaptive-heating-mvp.toml` | Config (eBUS, TSDB settings, Cosy windows, baseline, tuning) |
| `src/thermal/display.rs` | [[src/thermal/display.rs#bisect_mwt_for_room]], [[src/thermal/display.rs#solve_equilibrium_temps]] |
| `data/canonical/thermal_geometry.json` | Room geometry for solver |
| `deploy/adaptive-heating-mvp.service` | systemd unit for pi5data |
| `scripts/sync-to-pi5data.sh` | Sync sources to pi5data for native build |
