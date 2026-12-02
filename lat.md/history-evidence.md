# History Evidence

High-resolution history commands reconstruct fused heating and DHW evidence from the shared TSDB seam, with PostgreSQL as the intended primary store for retrospective analysis and regression anchors.

## Purpose

These commands answer historical questions that live status cannot. They summarise compact evidence first, then support narrow event drilldowns only when needed.

The default investigation shape is a rolling 7-day window ending now. Use exact windows only for named anchors, regression checks, or one already-identified event.

Representative history readers now run against PostgreSQL by default. Any surviving compatibility scaffolding is internal cleanup work tracked in [[tsdb-migration]], not an operator path.

## Heating History

`heating-history` builds a compact record of comfort, controller intent, and actuator response for one time window.

[[src/thermal/history.rs#heating_history_summary]] combines Leather and Aldora temperatures, outside temperature, heat curve, target flow, actual desired flow, actual flow, return temperature, controller mode changes, and controller events.

Derived event fields are designed for controller review rather than raw telemetry replay:

- `comfort_miss_periods` clip to waking hours only via [[src/thermal/history.rs#clip_period_to_waking_hours]]
- `likely_preheat_start` marks the first overnight-preheat style controller action
- `dhw_overlap_periods` detect heating windows contaminated by DHW demand
- `likely_sawtooth` flags repeated control alternation patterns

Default output is machine-readable JSON. `--human` is a compact operator summary, not the primary LLM interface.

## DHW History

`dhw-history` reconstructs one window of DHW evidence around cylinder state, charges, and comfort risk.

[[src/thermal/history.rs#dhw_history_summary]] summarises T1, `HwcStorageTemp`, estimated remaining litres, `HwcSFMode`, active charging state, and detected charge periods.

This command does not yet summarise `hmu HwcMode` or battery adequacy. Review those separately when investigating a historical scheduler decision; the supervised heating controller does not choose a DHW launch time.

The key interpretation rule is that T1 and lower-cylinder storage temperature can diverge sharply after draws. Historical review therefore treats T1, remaining litres, and crossover evidence as separate signals rather than collapsing them into one number.

For one nominated event at native detail, use `dhw-drilldown` instead of widening the whole review window.

## History Review

`history-review` is a summarising layer over the heating and DHW history commands, not the primary reconstruction engine.

[[src/main.rs#run_history_review]] calls the compact history summaries first, then adds heuristic verdicts for heating and/or DHW. Structured JSON is the default machine interface.

When the review uses the default rolling window, it can also include day-rounded `dhw_sessions` context. Exact `since`/`until` windows omit that extra summary because it could pull evidence from outside the requested window.

## Production Heating Trial

The controller couples verified Vaillant/adaptive transfers to the PostgreSQL ledger. The separate `scripts/pilot-trial.sh` helper queries that ledger and supports setup, exceptional reconciliation, comfort observations and manual study finish. It does not switch the plant.

Reports compare the periods in PostgreSQL, using MID electricity, DHW flow evidence, Leather day/night samples, outside temperature, and decision-log coverage. Unverified gaps are not attributed, and the first 24 elapsed hours of each period are shown separately for carryover. The report counts `too_cold`, `too_hot`, and explicit `ok` observations separately; no submission is not `ok`. Feedback and telemetry never establish occupancy, controller ownership, or a causal effect on their own.

See the [pilot trial operator runbook](../deploy/pilot-trial/OPERATIONS.md) for commands, evidence rules, and disposable TimescaleDB verification.

## Boundaries

Historical review is for retrospective evidence, not live control decisions.

- Start with the default 7-day-to-now window before selecting a special case
- Prefer `heating-history` / `dhw-history` over manual source stitching
- Treat `history-review` verdicts as heuristic summaries, not final truth
- Separate direct observations, derived fields, and warning-backed inferences when promoting facts into plan docs or `lat.md/`

## Afternoon comfort replay

[Afternoon replay SQL](../scripts/afternoon-replay.sql) tests whether a 12:45 UK-time forecast would have identified an afternoon needing earlier heat. It is retrospective, read-only and **not a live recommendation**. Run with `psql -XqAt -v ON_ERROR_STOP=1 -f scripts/afternoon-replay.sql` on an authorised energy database connection. The JSON contains aggregate scores and daily predicted/observed pairs; charge-end and heating-return times are minutes after 13:00 local. Null means unavailable, not zero.

The November 2026 replay uses the preceding 60 days where available, never the evaluated day's later readings for its prediction. It compares five earlier similar afternoons using cylinder lower temperature, recent draw-register change, outdoor temperature and DHW mode. Room predictions use changes on earlier days with similar room temperature, trend, weather and charge likelihood. Score DHW against compressor observations (not timer openings or proof of a full cylinder); score temperature against Leather’s lower band during 13:00–16:00 and 16:00–19:00, and against readings near 16:00 and 19:00 in Leather and Aldora. A room reading does not establish occupancy or comfort. Use clock-time and unchanged-temperature baselines before crediting a model. Grid-import and 19:00–22:00 available-battery readings are observed outcomes, not forecast inputs.

The replay uses measurement timestamps, not archived ingestion timestamps. Historical timer settings and control policy can differ, and no shifted-heat counterfactual is observed. It cannot demonstrate the benefit of extra heating. Do not enable a preheat rule on the basis of a month without below-band peak examples.

## Live pilot observation

For the supervised space-heating trial, `heating-pilot-observer.timer` on pi5data samples the controller's cached `/status` and the hub's cached `/api/hot-water` once a minute.

Inspect `public.heating_pilot_observation` in the energy database. A NULL payload means the expected response was unavailable or malformed; gaps in observation time are missing coverage, not proof that the house held its previous state. The observer does not change modes, force bus reads or write `dhw` checkpoints. Observe DHW separately using its own meter timestamps and eBUS history.

`bash scripts/verify-vaillant-period.sh --save` on pi5data force-reads the autonomous settings and all seven hot-water timers, checks the controller is disabled with no target or pending physical/ledger recovery before and after, and publishes a timestamped record under `~/.local/state/adaptive-heating-mvp/period-readbacks/` only on success. It is not a restore command and a snapshot is not proof of continuous control.

For a bounded, read-only natural-charge audit, run on pi5data: `docker exec -i timescaledb psql -X -v ON_ERROR_STOP=1 -U energy -d energy < ~/adaptive-heating-mvp/scripts/pilot-dhw-audit.sql`. It compares independent compressor episodes, timestamped Multical and storage samples, actual hub checkpoints and the latest API observation. The subsequent register span is meter movement, not usable litres; a near crossover in independent polls does not certify one in the hub. Gaps over 60 seconds split episodes. A blank full checkpoint means none was found before the next episode/report cutoff, not that the tank failed to heat.

On pi5data, `bash ~/adaptive-heating-mvp/scripts/pilot-trial.sh latest` shows the current recorded period and source freshness; use `report` for period comparisons, and `feedback ID OBSERVED_AT PERSON ROOM SENSATION` only for actual comfort observations. `heating-pilot-review.timer` archives the comparison, DHW audit and minute-observer coverage at 13:27:30 UTC daily in `~/.local/state/adaptive-heating-mvp/trial-reports/`. These are evidence reviews, not switches or expiry timers. Compare actual compressor status inside and outside the verified fixed timer windows; observed register advance is draw evidence, not usable litres.

The framed reader (`4a330ec`) supported a verified supervised house takeover, an observed physical heating-curve adjustment, and hand-back via the phone dashboard endpoint. That establishes that the switching path and adaptive adjustment worked on the house; it does not establish a comfort or energy benefit. Use the [operator runbook](../deploy/pilot-trial/OPERATIONS.md) and the live ledger and plant observations for new sign-offs. Diagnostic and deployment details are in Git.
