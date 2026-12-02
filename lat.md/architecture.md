# Architecture

Three Rust binaries sharing a thermal solver library. Data flows from emoncms and TSDB-backed house telemetry through analysis and modelling to live VRC 700 control.

## Binaries

The project produces three binaries from a single Cargo workspace with a library crate.

- **`heatpump-analysis`** (default binary): CLI for data sync, state classification, COP analysis, thermal modelling, DHW session analysis, and history review. ~1,411 lines in `main.rs` + modules.
- **`adaptive-heating-mvp`**: long-lived service on pi5data. Model-predictive heating controller with HTTP API. Depends on the thermal solver via `heatpump_analysis::thermal::bisect_mwt_for_room()`.
- **`thermal-regression-check`**: CI tool comparing thermal artifacts against baselines. 607 lines.

`src/lib.rs` exposes `pub mod thermal` so the adaptive controller can call solver functions as a library dependency. `thermal_geometry.json` must be deployed alongside the binary.

- **`ebus-core`** (library crate, `ebus-core/`): `no_std` eBUS protocol primitives — CRC-8, address classification, byte stuffing, telegram parsing, SYN-delimited framing. Ported from yuhu-ebus. 22 tests. Not yet integrated into the main workspace — standalone crate for future Pico W firmware.

## Module Dependencies

Analysis and thermal modules are decoupled. They share no config and use different data sources.

```
main.rs (CLI)
  ├── config.rs      (global singleton from config.toml)
  ├── emoncms.rs     (sync only)
  ├── db.rs          (SQLite: feeds, samples, sync_state)
  ├── analysis.rs    (state machine + Polars, no db.rs dependency)
  ├── gaps.rs        (bypasses db.rs, own SQLite tables)
  ├── octopus.rs     (reads config.toml octopus.data_dir)
  ├── overnight.rs   (backtest model)
  └── thermal.rs     (facade → 17 submodules, own ThermalConfig)

adaptive-heating-mvp.rs (separate binary)
  ├── heatpump_analysis::thermal (library crate)
  ├── model/adaptive-heating-mvp.toml (own config)
  ├── ebusd TCP :8888 (VRC 700 reads/writes)
  ├── TimescaleDB / PostgreSQL (latest-value reads + decision-log mirror)
  ├── Open-Meteo HTTP (hourly forecast)
  └── Axum HTTP :3031 (status, preview, trial, hand-back and feedback)
```

Key isolation: `analysis.rs` has no dependency on `db.rs` — operates purely on Polars DataFrames. `thermal.rs` has no dependency on `config.rs` — uses its own `ThermalConfig` from `model/thermal-config.toml`. `gaps.rs` bypasses `db.rs` entirely.

## Data Flow

Five distinct data paths serve different purposes.

### Sync Path

emoncms.org REST API → `emoncms.rs` → [[src/db.rs#sync_all]] → SQLite (samples table). Online, blocking, 100ms politeness delay.

### Analysis Path

SQLite → [[src/db.rs#load_dataframe]] → [[src/analysis.rs#enrich]] → analysis functions → stdout. Offline, Polars lazy evaluation.

### Thermal Model Path

The thermal model now reads through `thermal/tsdb.rs`, the PostgreSQL-only TSDB seam used by calibration, validation, diagnostics, operational checks, and CLI snapshots.

On pi5data the path is TSDB store → `thermal/tsdb.rs` → calibration/validation/operational → `artifacts/thermal/*.json`. Room temps come from Zigbee, outside from eBUS, HP state from BuildingCircuitFlow, MWT from FlowTemp/ReturnTemp, and PV from P3 CT.

### Live Control Path

Open-Meteo forecast drives the outer loop, which solves for minimum-electrical-input flow temperature via the thermal model. DHW and timer data are observation-only; no DHW launch or timer scheduling is part of the current controller actuator path.

The path is: Open-Meteo forecast → outer loop → trajectory-aware [[src/thermal/display.rs#bisect_mwt_for_room]] solve → target flow → inner loop → eBUS `Hc1HeatCurve` write. The controller now requires PostgreSQL for latest-value reads and mirrors each decision row into TimescaleDB, with local JSONL logging side-by-side.

Mobile controls: phone → z2m-hub (:3030) `/api/heating/*` → HTTP proxy → adaptive-heating-mvp (:3031) explicit preview, start and hand-back routes. Comfort feedback is relayed separately to the observation ledger and never controls the plant.

### History Evidence Path

`thermal/history.rs` uses PostgreSQL-first history readers fed by the shared TSDB seam and the thermal config's `[postgres]` conninfo.

`history-review` ([[src/main.rs#run_history_review]]) adds heuristic verdicts and optional day-rounded `dhw_sessions` context. History evidence is an operator-facing PostgreSQL path.

## Configuration

Four active config artifacts define four separate concerns.

| File | Used by | Concern |
|------|---------|---------|
| `config.toml` | CLI analysis modules | Domain constants, thresholds, feed IDs, radiators, battery coverage assumption, Octopus data path |
| `model/thermal-config.toml` | Thermal model + history commands | PostgreSQL conninfo for the TSDB seam, test nights, calibration bounds |
| `model/adaptive-heating-mvp.toml` | Adaptive controller | eBUS host, PostgreSQL conninfo, fallback Cosy windows, baseline, inner loop tuning |
| `artifacts/thermal/regression-thresholds.toml` | `thermal-regression-check` | Artifact regression gates |

`data/canonical/thermal_geometry.json` is the single source of truth for room geometry, consumed by both the thermal solver and the adaptive controller. `model/control-table.json` is legacy — no longer loaded (replaced by live solver in Phase 1b).

Tariff rate lookup and window discovery use the shared `octopus-tariff` crate (`~/git/octopus-tariff`), declared as a path dependency in `Cargo.toml`. [[src/octopus_tariff.rs]] is a thin re-export module that re-exports `TariffBook`, `CachedTariffWindows`, `TariffTimeWindow`, `format_windows`, `naive_time_to_night_offset`, `OctopusCredentials`, `RateInterval`, and `AgreementMinRate` from the shared crate, keeping `crate::octopus_tariff::*` paths stable inside heatpump-analysis. Unit rates AND tariff window times (Cosy + peak) come from the Octopus account API at runtime. The live controller caches the window structure as JSON at `tariff_cache_path` (default `~/.local/state/adaptive-heating-mvp/tariff-windows.json`); the cache is refreshed when older than 12 hours. `model/adaptive-heating-mvp.toml` `[[dhw.cosy_windows]]` entries are TOML fallbacks only — used when the API is unreachable at startup. `config.toml` retains only the battery-coverage assumption for pricing battery-backed non-lowest-rate demand.

## Documentation Topology

Markdown in this repo has distinct roles to avoid conflicting truths.

- `lat.md/` holds current structured truth for architecture, domain rules, constraints, infrastructure, and controller behaviour
- `plan.md` holds open work; status, verified readbacks and ledger periods, not a plan refresh, establish current heating ownership
- `docs/` and top-level markdown provide human explanations, runbooks, and other non-canonical narrative material; they should point back to `lat.md/` for live facts
- when first-party docs are condensed, durable operator/reference detail should stay in the active docs and old wording can be recovered from git history rather than a permanent mirror
- `docs/implementation-maps/` preserves the retired code-truth snapshots for human onboarding and file discovery, while `lat.md/src/` holds any file-level source pages that the project keeps alongside the thematic graph; otherwise use the source tree directly for implementation discovery
- vendored submodule docs remain upstream references and are not reconciled against project `lat.md/`

## Implicit Contracts

Assumptions that are not enforced by the type system but will break the system if violated.

### eBUS Availability

The controller requires ebusd on localhost:8888. It accepts a single value line followed by a blank line, without waiting for the TCP connection to close (4 KiB frame limit, three seconds per attempt). A prefix at EOF or timeout is not a reply. Missing or invalid critical data inhibits control.

Fixed-setting and heating-register checks use forced reads. A timeout with no reply bytes, or a framed `ERR: read timeout`, `ERR: arbitration lost` or `ERR: SYN received`, permits one fresh read on a new connection. Both attempts respect the original verification or control-input deadline; the full period scan still has 45 seconds. A mismatch, malformed reply or other error is final. Writes and trial POSTs are never retried by this policy.

### TSDB Topic and Field Naming

Room temperature topics must match between MQTT ingest, `adaptive-heating-mvp.toml` `[topics]`, and `thermal-config.toml` sensor_topics.

The emonth2 uses the `value` field while Zigbee sensors use `temperature`; PostgreSQL routing preserves that distinction.

### VRC 700 Baseline Safety

Service launch is passive. The controller locks its state-file writer and serialises transitions with the control loop. Startup, orderly shutdown and stopped-service recovery handle unfinished heating hand-back; a restart never grants fresh adaptive ownership. The physical readback and ledger closure can fail independently. See [[heating-control#Startup and Shutdown]] and the [operator runbook](../deploy/pilot-trial/OPERATIONS.md); do not infer a safe baseline from process exit.

### Thermal Solver Compilation

Since Phase 1b, `adaptive-heating-mvp` calls `bisect_mwt_for_room()` directly from the library crate. `thermal_geometry.json` must be deployed alongside the binary on pi5data. Solver runs in <1ms on ARM.

### Deployment Workflow

Build and test locally first. For an approved release, build the ARM64 binary natively against the Pi installation’s manifest and lockfile with `cargo build --locked --release --bin adaptive-heating-mvp`. Build in a staging directory, not over the executable used by systemd. The laptop's glibc and manifest are not suitable substitutes.

`scripts/sync-to-pi5data.sh` copies this controller's Rust sources only. It requires approval for the remote write; it does not install dependencies, replace the Pi manifest, lockfile, model files or settings, deploy a binary, restart the service, or switch the trial. Review any dependency or model changes separately.

Before replacing a binary, verify Vaillant hand-back and ledger attribution, confirm DHW is not charging, and retain a verified rollback of the installed binary and matching sources. After the approved restart, confirm the running binary hash, disabled status, no pending recovery, a no-write preview and the independent Vaillant baseline. Starting a trial is a separate decision. See the [operator runbook](../deploy/pilot-trial/OPERATIONS.md). Do not use the retired TSDB migration rehearsals as deployment or verification procedures.

### History Review Session Scope

`history-review` only includes `dhw_sessions` on rolling day windows. Exact `since`/`until` windows omit that summary because `dhw_sessions` is currently day-rounded and could include out-of-window evidence.
