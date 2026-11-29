# Heating trial operator runbook

Use the phone or controller client to change heating control. Use this ledger to compare periods of verified **Vaillant/VRC 700** and **adaptive** control for this installation. The ledger commands do not hand over control, start or stop services, restore settings, write telemetry, or require a Rust rebuild. Perform and verify any separately authorised handover before recording it. No trial dates are seeded.

## Install and start

On the target with the checkout containing this directory and `scripts/pilot-trial.sh`, run from its root:

```bash
bash scripts/pilot-trial.sh install
read -r -p 'Verified Vaillant start (ISO timestamp with offset): ' VERIFIED_FROM
read -r -p 'Verification evidence (no personal details): ' EVIDENCE
bash scripts/pilot-trial.sh start vaillant "$VERIFIED_FROM" "$EVIDENCE"
bash scripts/pilot-trial.sh latest
bash scripts/pilot-trial.sh report
```

By default this uses `docker exec -i timescaledb psql -U energy -d energy` on the Docker host. For a configured local `psql`, set `TIMESCALEDB_CONNINFO` to a libpq connection string before running the same commands (for example `export TIMESCALEDB_CONNINFO='service=energy'` with a configured service and passfile). The connection needs schema creation rights for installation and write access to the ledger for start/close/open/feedback; report/latest need schema USAGE and SELECT on the queried views and tables. Use the deployment's existing access provisioning; the installer does not create roles, alter telemetry, or grant access to observers.

To start with adaptive instead, replace `start vaillant` with `start adaptive` **only** if verified adaptive ownership begins the trial. Enter the actual verification time, not a planned time, the time you type the command, or the latest telemetry timestamp. Timestamps require an offset, e.g. `2024-10-27T01:00:00+01:00` equals `2024-10-27T00:00:00Z`. Output timestamps are UTC.

## Record handovers and comfort observations

**For live switches use the phone or the controller client**, not manual close/open. `bash scripts/switch-pilot-period.sh preview` sends a one-shot no-write preview. While home in daylight, `adaptive` selects the first supervised block with zone-off coasting disabled; `vaillant` requests verified hand-back for a control block. Both switches are controller/ledger operations. A failed read-back or ledger update is unconfirmed: inspect the status, period and settings before retrying. Do not fall back to old mode or kill toggles. To end the study, first return to Vaillant and verify the result, then use `bash scripts/pilot-trial.sh finish`. No timer or complaint ends the study.

If a read-back times out, check the response, controller status and ledger before doing anything else. An independently verified Vaillant snapshot can reopen a gap at its verification time; do not backdate it. The read-only verifier requires no physical or ledger recovery pending.

The lower-level ledger commands below are for initialisation or an operator reconciling an independently verified gap, not a substitute for switching the plant.

1. Verify Vaillant ownership from the approved baseline/settings readback and the absence of adaptive writes; verify adaptive ownership from controller status and expected actuator readback. A decision row alone proves neither. Record the check and, if available, a reference to the corroborating evidence in a single-line note.
2. Close the current period at the **exclusive end of verified attribution**. If the takeover time is uncertain, close on the conservative side at the last defensible boundary; leave the uncertain interval unverified. Open the next period only once its mode and start are verified. If verification never arrives, leave the ledger closed. An exact, verified transition can use the same instant for both boundaries.
3. Record only an actual comfort observation. Use its actual time, not the time of entry. The allowed person values are Jack, Carol, Elvina, Aldora and Sterling (case-sensitive). Room is trimmed free text of 1–80 characters, with no control characters. Do not include occupancy assumptions, medical information or other personal details in free text.

```bash
read -r -p 'Exclusive end of prior verified period: ' VERIFIED_UNTIL
read -r -p 'Prior mode end evidence: ' EVIDENCE
bash scripts/pilot-trial.sh close "$VERIFIED_UNTIL" "$EVIDENCE"

# After verifying that adaptive has taken over:
read -r -p 'Verified adaptive start: ' VERIFIED_FROM
read -r -p 'Adaptive readback evidence: ' EVIDENCE
bash scripts/pilot-trial.sh open adaptive "$VERIFIED_FROM" "$EVIDENCE"

read -r -p 'Stable observation ID: ' OBSERVATION_ID
read -r -p 'When it was observed (RFC3339 with offset): ' OBSERVED_AT
read -r -p 'Person: ' PERSON
read -r -p 'Room: ' ROOM
read -r -p 'Sensation (too_hot, too_cold, or ok): ' SENSATION
bash scripts/pilot-trial.sh feedback "$OBSERVATION_ID" "$OBSERVED_AT" "$PERSON" "$ROOM" "$SENSATION"
```

For verified fallback, close and then open `vaillant`. Repeating the same operation with the same instant/evidence (or the same observation ID and contents) is a no-op, even after later handovers. Conflicting retries fail; the CLI has no overwrite, deletion, or backfill-by-guessing command. While a verified period remains open, it is attributed through the query cutoff; close promptly when verification no longer applies.

On an existing ledger, rerun `bash scripts/pilot-trial.sh install` **before** using the new controller or report queries. The upgrade widens the sensation check in place without rewriting existing observations. Only legacy Aldora/`too_cold` observations may have an unknown room. Old two-field HTTP requests and `feedback ID OBSERVED_AT [NOTE]` still mean Aldora/`too_cold` with unknown room. Legacy and general observations share one ID namespace. Times are compared as instants at PostgreSQL microsecond precision; the ledger rejects future observation times. The phone fills a blank time using its clock and must reuse that timestamp on retry.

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

Each feedback row shows person, room (unknown for legacy reports), sensation, observed time and recording time. `latest` shows the most recent explicit observation, or no row if none exists at the cutoff. The comparison counts `too_hot`, `too_cold`, and explicitly submitted `ok` separately. All three counts are zero in a slice with no feedback; no report is not confirmation of comfort.

Temperature summaries use finite readings in broad plausibility bounds (rooms 0–50°C, outside −50–60°C excluding nonzero float32 subnormals); flow uses 0–3000 L/h. Compare like weather and time-of-day with adequate source coverage and review DHW and carryover before drawing conclusions. This is an observational trial, not a weather-normalised savings estimate, automated safety gate, or causal claim.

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

The phone fixture checks all three sensations, saved fields, retries, conflicts, and that feedback leaves eBUS writes, controller mode and period attribution unchanged.
