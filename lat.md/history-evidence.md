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

This command does not yet summarise `hmu HwcMode` or battery adequacy. Those are intended scheduler inputs and must currently be reviewed separately when analysing why one DHW launch time was preferred over another.

The key interpretation rule is that T1 and lower-cylinder storage temperature can diverge sharply after draws. Historical review therefore treats T1, remaining litres, and crossover evidence as separate signals rather than collapsing them into one number.

For one nominated event at native detail, use `dhw-drilldown` instead of widening the whole review window.

## History Review

`history-review` is a summarising layer over the heating and DHW history commands, not the primary reconstruction engine.

[[src/main.rs#run_history_review]] calls the compact history summaries first, then adds heuristic verdicts for heating and/or DHW. Structured JSON is the default machine interface.

When the review uses the default rolling window, it can also include day-rounded `dhw_sessions` context. Exact `since`/`until` windows omit that extra summary because it could pull evidence from outside the requested window.

## Production Heating Trial

The standalone `scripts/pilot-trial.sh` CLI records one trial with verified Vaillant/adaptive periods and timestamped household comfort observations. It does not change control or require a Rust rebuild.

Reports compare the periods in PostgreSQL, using MID electricity, DHW flow evidence, Leather day/night samples, outside temperature, and decision-log coverage. Unverified gaps are not attributed, and the first 24 elapsed hours of each period are shown separately for carryover. The report counts `too_cold`, `too_hot`, and explicit `ok` observations separately; no submission is not `ok`. Feedback and telemetry never establish occupancy, controller ownership, or a causal effect on their own.

See the [pilot trial operator runbook](../deploy/pilot-trial/OPERATIONS.md) for commands, evidence rules, and disposable TimescaleDB verification.

## Boundaries

Historical review is for retrospective evidence, not live control decisions.

- Start with the default 7-day-to-now window before selecting a special case
- Prefer `heating-history` / `dhw-history` over manual source stitching
- Treat `history-review` verdicts as heuristic summaries, not final truth
- Separate direct observations, derived fields, and warning-backed inferences when promoting facts into plan docs or `lat.md/`

## Live pilot observation

During the November supervised space-heating trial, `heating-pilot-observer.timer` on pi5data samples the controller's cached `/status` and the hub's cached `/api/hot-water` once a minute.

Inspect `public.heating_pilot_observation` in the energy database. A NULL payload means the expected response was unavailable or malformed; gaps in observation time are missing coverage, not proof that the house held its previous state. The observer does not change modes, force bus reads or write `dhw` checkpoints. Observe DHW separately using its own meter timestamps and eBUS history.

`bash scripts/verify-vaillant-period.sh --save` on pi5data force-reads the autonomous settings and all seven hot-water timers, checks the controller is disabled with no target before and after, and publishes a timestamped record under `~/.local/state/adaptive-heating-mvp/period-readbacks/` only on success. It is not a restore command and a snapshot is not proof of continuous control. The first verified snapshot ended at 2026-11-29 13:27:00 UTC; minute observation began at 13:28:07 UTC.

For a bounded, read-only natural-charge audit, run on pi5data: `docker exec -i timescaledb psql -X -v ON_ERROR_STOP=1 -U energy -d energy < ~/adaptive-heating-mvp/scripts/pilot-dhw-audit.sql`. It compares independent compressor episodes, timestamped Multical and storage samples, actual hub checkpoints and the latest API observation. The subsequent register span is meter movement, not usable litres; a near crossover in independent polls does not certify one in the hub. Gaps over 60 seconds split episodes. A blank full checkpoint means none was found before the next episode/report cutoff, not that the tank failed to heat.

On pi5data, `bash ~/adaptive-heating-mvp/scripts/pilot-trial.sh latest` shows the current recorded period and source freshness; use `report` for period comparisons, and `feedback ID OBSERVED_AT PERSON ROOM SENSATION` only for actual comfort observations. `heating-pilot-review.timer` archives the comparison, DHW audit and minute-observer coverage at 13:27:30 UTC daily in `~/.local/state/adaptive-heating-mvp/trial-reports/`. These are evidence reviews, not switches or expiry timers. Compare actual compressor status inside and outside the verified fixed timer windows; observed register advance is draw evidence, not usable litres.

On 2026-11-29 the heating-only controller and matching phone UI were deployed. The phone rendered at 360 px and returned a live no-write preview. Switching, a real control-loop adjustment and feedback idempotence were tested through both binaries against an isolated bus and database, not by starting adaptive heating in the house.

Live hand-back verification encountered intermittent eBUS timeouts and a wrong-symbol reply despite the underlying heating baseline. Automatic recovery verified the heating settings; an independent forced read of the heating settings and all seven Vaillant DHW timers completed at 14:44:09 UTC. The ledger reopened Vaillant then, leaving both unverified gaps intact. No live adaptive period or feedback was created by these tests. These afternoon checks preceded the supervised start attempt.

At 18:00 UTC on 29 November a single supervised start request aborted. Recovery reported failed heating-register reads; that does not establish which takeover operation failed or whether a setting briefly changed. Independent forced reads at 18:02:37 confirmed Vaillant control (zone auto, curve 0.55, minimum flow 20°C) and the fixed DHW settings and timers. No adaptive period was verified; 18:00:34–18:02:37 UTC remains unscored.

A separate read-only diagnostic after 19:03 UTC (pi5data: `~/.local/state/adaptive-heating-mvp/diagnostics/20261129T190342Z-reads`) saw a complete minimum-flow reply at 2.315 s but EOF at 3.003 s, beyond the deployed reader’s three-second reply budget. It also observed genuine bus errors: SYN received, read timeout and arbitration lost. Both 15-register diagnostic scans passed, the second with two fresh reads. These were independent probes, not a successful activation or proof of the exact 18:00 failure.

On 30 November the old controller reader passed a live baseline scan, but reproduced `os error 11` when a loopback peer sent a complete heating-curve reply and kept the connection open. The patched reader passed that same test. At 14:20 UTC it also verified the complete 15-register Vaillant baseline twice through the real `pi5data` ebusd (3.79 s and 4.03 s, no retries). The local probe called the controller’s period verifier through a proxy that allowed only those forced reads. Live status stayed disabled with no target or pending recovery; the adapter firmware was unchanged. These checks validated reads only; they preceded deployment.

At 14:34:37 UTC on 30 November the patched native ARM64 binary was deployed on pi5data with adaptive heating disabled. The restart guard saw space-heating compressor active, pump on and DHW special mode auto. The running binary matched `cdf57a4b1e222c9ccbb0a2d17856b453cd58ab0025bdb7ca7070e3ca62f066e8`; the installed TOML and saved mode were unchanged. A no-write preview through the hub returned fresh live measurements (VRC requested flow 29.45°C, measured flow 29.68°C; proposed target 28.74°C). At 14:35:02 UTC an independent check confirmed all 15 baseline settings, including all seven DHW timers. The original Vaillant ledger period remained open; neither takeover nor live hand-back was exercised. Verified prior binary and sources: `pi5data:/var/backups/adaptive-heating-mvp/20261130T143405Z-framed-reader.4UOsIWpO/`.
