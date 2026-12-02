# Heating trial operator runbook

Use this procedure to compare supervised **space heating** with normal **Vaillant/VRC 700** control. The phone and Bash client send requests to the same running controller. Only the controller switches heating and records the corresponding period. The Vaillant retains hot water and its fixed timers. A running service is not an active adaptive period.

## Check first

On the phone, open `http://pi5data:3030/` → **Space heating**. There is one status-dependent button, not three mode buttons. For the CLI examples use Bash **on pi5data**, from `~/adaptive-heating-mvp`, with the installed service running. Start with read-only checks:

```bash
cd ~/adaptive-heating-mvp
curl -fsS http://127.0.0.1:3031/status
bash scripts/pilot-trial.sh latest
```

Read `mode`, `last_reason`, `target_flow_c`, `handback_pending` and `ledger_close_pending` alongside the recorded mode, period start and source freshness. The phone obtains status via `GET /api/heating/status` → `GET /status`. These checks answer different questions: what the software is doing, what still needs recovery, and which period is attributable. If they disagree, or the phone says **Status unavailable**, investigate; don't infer ownership from the button, a decision row or a saved mode file.

## Preview, start and return

Choose **one** client per action. Rows are alternatives, not a script to run in sequence. Start and hand-back can write real heating settings and change attribution: each requires approval for that operation. For the first supervised block start while home in daylight and able to watch the result and hand back; this is an operator check, not a daylight or occupancy interlock. Hand back and verify before leaving it unsupervised. Do not set the wall panel to Night or enable Vaillant’s own adaptive heat curve; neither starts this controller.

| Action on phone | Bash client | HTTP POST: hub (:3030) → controller (:3031) |
|---|---|---|
| No preview button | `bash scripts/switch-pilot-period.sh preview` | `/api/heating/action/preview` → `/mode/heating_preview` |
| **Start adaptive period**; confirm the prompt | `bash scripts/switch-pilot-period.sh adaptive` | `/api/heating/action/start-trial` → `/mode/heating_trial` |
| **Return to Vaillant control** | `bash scripts/switch-pilot-period.sh vaillant` | `/api/heating/action/handback` → `/handback` |

- **Preview:** examine observed temperatures, freshness, the proposed outer-loop curve and one-minute feedback (or hold reason), and the DHW timer opportunity. It appends `~/.local/state/adaptive-heating-mvp/heating-preview.jsonl`, separate from real decisions (`actions.jsonl` and the PostgreSQL `adaptive_heating_mvp` table). No plant write or period change. An opportunity isn't a charge; a successful preview isn't takeover or a prediction of measured savings.
- **Start:** the controller requires fresh Leather and valid outdoor/plant inputs, a heating-compatible status, an acceptable maximum flow, a verified Vaillant baseline and a usable ledger. It ends verified prior attribution before a takeover write. Look for `ok: true`, `action: activated`, `mode: heating_trial` and verified initial curve 0.55, minimum flow 19°C, zone night (setpoint 19°C). The controller checks the fixed settings too, then opens the adaptive period. Check `latest` for `adaptive` and watch subsequent actual decisions and temperatures; the initial settings aren't evidence that the loop subsequently adjusted the curve.
- **Supervise:** the loop targets Leather at 20.5°C by day and a 20°C floor overnight. It adjusts the heating curve, not the setpoint, hot water, timers or battery. It does not switch the zone off to coast. DHW, defrost or unverified critical inputs inhibit adjustments; a hold does not hand back or end the study. Observe comfort, overrides, missing decisions and plant response. Use explicit hand-back when returning control; don't rely on a report, timer or restart.
- **Hand-back:** look for **Hand-back verified.** or a successful controller response with the three verified settings: `Hc1HeatCurve=0.55`, `Hc1MinFlowTempDesired=20`, `Z1OpMode=auto`. Check disabled mode, no target, both pending flags false, and `latest` showing Vaillant for an ongoing study. The fixed checks include zone day/night 21/19°C, DHW auto/auto, target 45°C and all seven timers (04:00–07:00, 13:00–16:00, 22:00–end of day). Verified hand-back starts or preserves a control period; it neither resumes adaptive heating on repeat nor ends the study.

**If a request times out, fails or is unconfirmed:** do not resend it blindly, send the other client's POST, or use a legacy toggle. Read status and `latest`; inspect the response, `journalctl -u adaptive-heating-mvp --since '1 hour ago'` and forced readbacks. Physical recovery is attempted even when ledger closure fails; neither a disabled flag nor an error proves what happened at the plant. Leave the interval unscored until verified. With disabled mode, no target and neither recovery flag pending, `bash scripts/verify-vaillant-period.sh --save` can independently check Vaillant and save the complete timestamped snapshot. It does not restore settings or open a period. Do not backdate attribution to the request time.

**Unsupported for switching:** occupied/away/short-absence/monitor-only, disabled and kill POSTs; manual register or timer writes; starting a second service; editing state; and ledger `start/open/close`. At checkpoint `4a330ec`, `/kill` and `/mode/disabled` still call hand-back; the revised router rejects them. Never probe legacy routes on the plant. `restore-baseline` is a stopped-service maintenance command, not a second client. Restart is passive with recovery of unfinished hand-back, never automatic adaptive resumption.

## Comfort and study end

In **Room comfort**, choose the person, actual room and **Too hot**, **Too cold** or **OK (comfortable)**, then **Save comfort report**. Use the observation time (blank uses phone time). This records evidence in either period; it does not change heating. The hub relays `POST /api/heating/feedback` to `POST /trial/feedback`. On retry retain the same `observation_id`, `observed_at`, person, room and sensation. A saved report echoes the observation and a separate `recorded_at`; changing details under the same ID conflicts (controller HTTP 409). The CLI equivalent is `bash scripts/pilot-trial.sh feedback ID OBSERVED_AT PERSON ROOM SENSATION`; see the accepted fields below. Silence is not an OK report.

Only if the operator decides to **end the study**, first hand back and verify, then run `bash scripts/pilot-trial.sh finish`. This independently checks Vaillant before finishing the ledger; an ordinary control period, a complaint or a daily report does not finish it.

## Query and interpret

```bash
bash scripts/pilot-trial.sh latest
bash scripts/pilot-trial.sh report
# Optional exact windows, using already-set verified timestamp strings:
bash scripts/pilot-trial.sh latest "$AS_OF"
bash scripts/pilot-trial.sh report "$FROM" "$UNTIL"
```

`report` recomputes evidence for each recorded period and phase without merging repeated periods of the same mode. The optional window is `[FROM, UNTIL)`, clipped to now. `latest AT` shows period attribution and telemetry at or before `AT`. Historical queries use the ledger as known **now**, not a reconstruction of what the operator had already logged at that time. Unverified handover gaps are shown but never scored; feedback in gaps or before the first period remains visible without a verified mode. The PostgreSQL views `pilot_trial.timeline`, `pilot_trial.comparison_windows`, and `pilot_trial.feedback_attribution` can also be queried directly.

| Evidence | Meaning and limits |
|---|---|
| Carryover | First 24 **elapsed** hours after every verified start, including the first period. Reported separately, not a claim that the building has equilibrated after 24 h. |
| Controller | `adaptive_heating_mvp` decision count, last timestamp, and longest silence including window edges. No adaptive rows is missing decision evidence, not a service diagnosis. Disabled hold rows are expected in Vaillant control; even recent rows do not prove actuation. |
| Energy | Whole heat-pump MID counter `heatpump."electric_Energy"` in cumulative kWh, including DHW and standby. Only nonnegative adjacent deltas no more than 60 seconds apart, with both endpoints inside the comparison slice, contribute. Counter drops, invalid samples, and long gaps break coverage; no reset repair, interpolation, or space-heating subtraction. An observed zero with coverage differs from a missing result. Compare duration and meter coverage before interpreting totals. |
| Fixed DHW opportunities | The separate compressor section compares independent DHW status samples inside and outside the verified timer windows and reports monotonic draw-register advances with coverage. Never interpret these as usable litres. |
| Weather and DHW | `ebusd_poll.OutsideTemp` mean of observed minute means, and number of valid `BuildingCircuitFlow` minutes with any sample above 900 L/h. This is a charge-flow proxy, not exact runtime, water use, or DHW electricity. No flow samples means unknown, not zero charge minutes. |
| Leather | `emonth.temperature` minute means. London clock day is `[07:00, 23:00)` with 20–21°C band; night uses the 20°C floor. Shows sampled/missing slots and below/above-band counts among observed slots only. Slot counts include partial edge slots and handle London DST. They are not durations or occupancy estimates. |
| Aldora | `zigbee` device `aldora_temp_humid` gives observed sensor context only. Only feedback explicitly naming the room `aldora` (case-insensitive) includes the latest valid reading no more than 30 minutes **before or at** observation time, if any. Unknown rooms and other rooms have no attached Aldora reading. |

Each feedback row shows person, room (unknown for legacy reports), sensation, observed time and recording time. `latest` shows the most recent explicit observation, or no row if none exists at the cutoff. Expect feedback mostly when a room feels too hot or too cold; no routine OK reports are required. The comparison counts `too_hot`, `too_cold`, and explicitly submitted `ok` separately. All three counts are zero in a slice with no feedback; no report is not confirmation of comfort.

Temperature summaries use finite readings in broad plausibility bounds (rooms 0–50°C, outside −50–60°C excluding nonzero float32 subnormals); flow uses 0–3000 L/h. Compare like weather and time-of-day with adequate source coverage and review DHW and carryover before drawing conclusions. This is an observational trial, not a weather-normalised savings estimate, automated safety gate, or causal claim.

## Ledger setup and exceptional reconciliation

Not needed for normal switches. On a new installation, with database approval, run `bash scripts/pilot-trial.sh install`; for this study initialise once with `bash scripts/pilot-trial.sh start vaillant "$VERIFIED_FROM" "$EVIDENCE"` **after** independent verification. Use the actual offset-qualified verification timestamp and a brief readback reference, not a planned time. Re-running install on an old ledger upgrades feedback support without rewriting observations. Do not start another study for a new period.

Only to reconcile an independently evidenced gap: `close VERIFIED_UNTIL EVIDENCE` on the ledger helper ends verified attribution at an exclusive boundary; `open vaillant VERIFIED_FROM EVIDENCE` records the verified snapshot time, never the preceding uncertain interval. Neither changes physical control. Leave it closed without evidence. Identical retries are idempotent; conflicting retries fail.

The helper defaults to local Docker TimescaleDB (energy/energy); a configured local psql can use `TIMESCALEDB_CONNINFO`. Install needs schema creation rights; changes need ledger write access; latest/report need USAGE and SELECT. Use existing provisioning. CLI feedback accepts Jack, Carol, Elvina, Aldora or Sterling, a trimmed room of 1–80 characters without controls, and `too_hot`, `too_cold` or `ok`. Use RFC3339 with offset and avoid personal details in free text. Legacy timestamp-only reports mean Aldora/too_cold, unknown room.

## Disposable verification

```bash
bash scripts/test-pilot-trial.sh
# Or use the local Podman runtime:
CONTAINER_RUNTIME=podman bash scripts/test-pilot-trial.sh
```

The test creates an isolated TimescaleDB container, fixtures for the existing hypertables, and a disposable `pilot_trial` schema. It tests the Docker and configured-psql CLI paths without targeting any existing database, publishes no ports, and cleans up its container and test data.

To exercise the real hub proxy, controller, and fake eBUS in an isolated Podman network namespace, pass the two locally built executables:

```bash
bash scripts/test-pilot-phone.sh target/debug/adaptive-heating-mvp "$HOME/git/z2m-hub/target/debug/z2m-hub"
```

The fixture exercises preview, verified transfers, a model decision, partial failure, feedback and rejected legacy controller POSTs with a fake bus and disposable ledger. See [history evidence](../../lat.md/history-evidence.md#live-pilot-observation) for actual observation sources. A fixture pass is not a supervised house transfer, proof of continuous ownership or evidence of a comfort or electricity benefit.
