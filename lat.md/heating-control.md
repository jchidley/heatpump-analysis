# Heating Control

V2 model-predictive controller for the Vaillant aroTHERM Plus. Only the adaptive controller actuates trial space heating. The hub proxies requests; the Vaillant owns DHW. Use the [operator runbook](../deploy/pilot-trial/OPERATIONS.md) to identify the current period or request a transfer.

## Control Objective

The implemented loop tracks 20.5°C in Leather by day (07:00–23:00 London) and a 20°C overnight floor. It uses the heating curve to track that trajectory; it does not use room feedback, tariff or battery state to choose when to heat. See the [heating plan](../docs/heating-plan.md) for how to judge household comfort and energy use.

## Two-Loop Architecture

VRC 700 treated as a black box. `Z1OpMode=night` (SP=19) on explicit adaptive activation eliminates Optimum Start and timer interference. Inner loop closes on `Hc1ActualFlowTempDesired` readback.

### Outer Loop

Runs every 900s ([[src/bin/adaptive-heating-mvp.rs#run_outer_cycle]]). Open-Meteo forecast + live thermal solver ([[src/thermal/display.rs#bisect_mwt_for_room]]) → target flow temp → initial curve guess via [[src/bin/adaptive-heating-mvp.rs#calculate_required_curve_for_target]].

The solve uses forecast temperature and solar irradiance, or live outdoor temperature and zero forecast solar if unavailable. `ForecastCache` refreshes every 3600s. When compressor is not actively heating, falls back to `default_delta_t_c` (4.0°C) instead of live flow-return ΔT — prevents target oscillation when flow ≈ return. At the warm low-load end, when forecast outside is within 5°C of the VRC setpoint (19°C) and required flow is ≤28.5°C, the outer loop no longer inverts the heat-curve formula because that mapping becomes ill-conditioned; it seeds the known-safe baseline curve (0.55) and suppresses inner-loop flow chasing so the 60-second loop cannot ramp to curve 4.00 for a 26–27°C target. During active heating, the outer loop also avoids ratcheting the curve back down when the model seed is below the current curve but `Hc1ActualFlowTempDesired` is still materially below `target_flow_c`; this stops the 15-minute loop from fighting the 60-second feedback loop while the VRC is still converging. During DHW or defrost, the controller clears the heating target and records `hold_busy` rather than adjusting heating.

Space-heating demand is generated from a Leather trajectory. During waking hours the target is the midband comfort setpoint (20.5°C). Overnight the target steps down to the comfort-band floor (20.0°C) — a flat hold, not a ramp. See [[heating-control#Overnight Strategy#Trajectory Logic]].

Cylinder temperature/mode and battery telemetry are read for observation and decision logging only. The previous DHW scheduler and morning-timer fallback behavior is not a current actuator path: DHW timers are fixed/observational, and the controller does not launch DHW via `HwcSFMode=load`. The headroom estimate does not authorise a charge.

### Inner Loop

Runs every ~60s ([[src/bin/adaptive-heating-mvp.rs#run_inner_cycle]]). Proportional feedback: `error = target_flow - Hc1ActualFlowTempDesired`, `curve += gain × error`.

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

Only `heating_trial` authorises adaptive adjustments. The phone presents one start/return button; preview is a separate CLI/API calculation. Legacy persisted modes may require recovery but cannot authorise a loop write. For actions, routes and verified results see the [runbook](../deploy/pilot-trial/OPERATIONS.md). A control period is not the end of a trial; see [[history-evidence#Production Heating Trial]].

Invalid or stale critical inputs inhibit adjustments and invalidate the one-minute target rather than ending the trial. Genuine 0°C outdoors is valid; float32 subnormal inputs are not. A positive DHW pump or compressor indication inhibits heating; unknown status cannot authorise a write. Manual overrides and service failure must remain visible in the trial evidence.

## Overnight Strategy

The first supervised block uses the thermal solver day and night, without commanding zone-off coasting.

### Coast Mechanism

Zone-off coasting was a feature of the spring pilot, not the current supervised block. The adaptive write path must not turn off heating and then leave it off after a sensor fault. Normal Vaillant operation on control days remains timer-driven.

### Trajectory Logic

`[[src/bin/adaptive-heating-mvp.rs#overnight_target_leather]]` returns a flat overnight target at the comfort-band floor (20.0°C), not a ramp.

The model targets the lowest flow it estimates will maintain the overnight floor (target minus 0.5°C, bounded below by setpoint), then steps to 20.5°C at 07:00. A slow room response (Leather τ ≈36 h) makes late reheating costly in simulations. This motivates a flat target, not a measured saving or an instruction to coast.

### 466-Night Analysis

All 466 historical nights (Oct 2024 – Apr 2026) ran at curve=0.55, SP=19, MinFlow=20. Flow temps were 24–40°C depending on outside temp — never lower. Leather dropped 0.8–1.3°C. That sample cannot establish the performance of the current overnight policy.

COP improves significantly at lower flow temps (from 1,067 heating samples):

| Outside | Flow 25–30°C | Flow 30–35°C | Flow 35–40°C |
|---|---|---|---|
| 5–8°C | COP 5.2 | COP 4.5 | COP 3.5 |
| 8–12°C | COP 5.9 | COP 5.4 | — |
| 12–18°C | COP 6.3 | COP 5.8 | — |

The historical modelling motivates lower-flow trials but is not a measured saving. Evaluate electricity together with both rooms’ comfort and matched operating conditions.

### Per-Room Comfort Implications

The controller targets Leather but all rooms are on the same circuit. Empirical τ varies 22–57h across rooms (see [[thermal-model#Empirical Room Time Constants]]), so overnight cooling rates differ.

A Leather target is not a whole-house comfort guarantee. Observe Aldora temperatures and actual household reports in both modes; don't infer occupancy or comfort from missing reports. The [[plan#Plan#Heating Controller#Active Work#Open: Elvina Overnight Comfort (Accepted Occupant Preference)]] entry records the accepted ventilation trade-off.

### DHW observation and retired scheduling

The former DHW scheduler and timer writes were removed from the controller.

Cosy/overnight battery gates, volume triggers and T1 prediction no longer drive it. Headroom is logged as an observation, not a charge decision; no controller DHW activation or timer maintenance is claimed. The latest DHW volume query still treats the newest row as authoritative, including NULL or invalid values, rather than reviving an older reading. Historical scheduling details remain in git history.

Imported tariff windows ending at `00:00` are normalized to `23:59` for same-day runtime matching. For any future timer writer, eBUS end-of-day encoding must be `-:-`, not raw `00:00`; no current controller timer writer implements this conversion.

## Design lessons

- Fixed ±0.10 curve steps chasing 15-minute room readings oscillated; use the thermal estimate and close feedback on requested flow instead. Don't fit a running room-offset EMA to overnight cooling.
- A low curve is not an off switch: the minimum flow floor still applies. Zone-off coasting is excluded; the old state-file marker exists for recovery only.
- Do not chase a zero standby flow demand, invert the curve near its warm-end singularity, or reset a curve down while the inner loop is still converging. The guards above address different failures.
- Forecasts, headroom and timer opportunities are not proof of delivered heat. Measure the outcome. Earlier pilot tuning and simulations are in Git.

## Writable eBUS Registers

| VRC 700 register | Approved controller use |
|---|---|
| `Hc1HeatCurve` | Trial seed and feedback (0.10–4.00); baseline 0.55 |
| `Hc1MinFlowTempDesired` | 19°C on takeover; 20°C on hand-back |
| `Z1OpMode` | Night on takeover; auto on hand-back. No off or day command. |

DHW operating and special modes, DHW target, all seven timers and zone setpoints are verified, never repaired by this writer. No direct HMU override.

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
