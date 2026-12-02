<!-- code-truth: 9c24a09 -->

# Architecture

Historical implementation snapshot. The heating modes, kill toggle and startup behaviour below are retired; use the [heating trial operator runbook](../../deploy/pilot-trial/OPERATIONS.md), not these routes.

## Module Dependency Graph

```
main.rs (CLI)
  ├── config.rs      (load at startup, global singleton)
  ├── emoncms.rs     (reads config for base_url)
  ├── db.rs          (reads config for feed IDs, sync start)
  │     └── emoncms.rs (sync only)
  ├── analysis.rs    (reads config for thresholds, house, gas_era, arotherm)
  │     └── config.rs
  ├── gaps.rs        (reads config for feed IDs, thresholds)
  │     └── config.rs
  ├── octopus.rs     (reads config for thresholds, gas_era)
  │     └── config.rs
  ├── octopus_tariff.rs (re-exports shared octopus-tariff crate)
  ├── overnight.rs   (reads config.tariff; uses analysis::enrich + octopus_tariff)
  │     └── analysis.rs, config.rs, octopus_tariff.rs
  └── thermal.rs     (thin facade — re-exports from 17 submodules)
        └── thermal/  (own config from model/thermal-config.toml)
              └── display.rs  (equilibrium solver, MWT bisection, control table)
              └── dhw_sessions.rs  (DHW draw/charge analysis)

lib.rs (library crate)
  └── thermal.rs (re-exports solver: bisect_mwt_for_room, solve_equilibrium_temps)

adaptive-heating-mvp.rs (separate binary, depends on heatpump_analysis lib)
  ├── heatpump_analysis::thermal::bisect_mwt_for_room() (live solver)
  ├── model/adaptive-heating-mvp.toml (own TOML config)
  ├── data/canonical/thermal_geometry.json (room geometry for solver)
  ├── ebusd TCP (localhost:8888)
  ├── PostgreSQL / TimescaleDB
  ├── Open-Meteo HTTP (forecast API)
  ├── Axum HTTP API (:3031)
  └── JSONL + PostgreSQL logging
```

Key constraints:
- **analysis.rs has no dependency on db.rs or emoncms.rs** — operates purely on Polars DataFrames
- **thermal.rs has no dependency on config.rs** — uses its own `ThermalConfig`
- **adaptive-heating-mvp depends on the thermal solver** via `heatpump_analysis::thermal::bisect_mwt_for_room()` (since Phase 1b). Uses its own config, PostgreSQL-backed latest-value reads, its own eBUS access, and its own forecast client. The thermal module is compiled into the binary as a library dependency.
- **gaps.rs bypasses db.rs** — writes directly to `simulated_samples` and `gap_log` tables

## Data Flow

### Sync path (online)

```
emoncms.org API → emoncms.rs::Client → db.rs::sync_all() → SQLite (samples table)
```

### Analysis path (offline)

```
SQLite → db.rs::load_dataframe() → analysis.rs::enrich() → analysis functions → stdout
```

### Thermal model path (live PostgreSQL)

```
PostgreSQL / TimescaleDB (pi5data:5432, db "energy")
  ├── room temps (zigbee2mqtt/*_temp_humid, emon/emonth2_23/temperature)
  ├── outside temp (ebusd/poll/OutsideTemp)
  ├── HP state (ebusd/poll/BuildingCircuitFlow, StatuscodeNum)
  ├── MWT (ebusd/poll/FlowTemp, ReturnTemp)
  ├── PV power (emon/EmonPi2/P3)
  │
  └──→ PostgreSQL/TimescaleDB readers
                                 │
                                 └──→ thermal.rs (calibrate / validate / operational)
                                               │
                                               └──→ artifacts/thermal/*.json
```

### Adaptive heating control path

See [heating control](../../lat.md/heating-control.md) for the two loops and the heating-only register boundary.

### Mobile control path

See the [trial runbook](../../deploy/pilot-trial/OPERATIONS.md) for the supported phone and controller routes.

## Implicit Contracts

### eBUS availability

See the [controller I/O contract](../../lat.md/architecture.md#implicit-contracts) for verification, deadlines and transient reads.

### Telemetry topic naming

Room temperature topics must match between:
- the shared ingest/routing layer (what gets written)
- `model/adaptive-heating-mvp.toml` `[topics]` (what gets queried)
- `model/thermal-config.toml` sensor_topics (what thermal model uses)

The emonth2 uses `value` while Zigbee sensors use `temperature`. PostgreSQL routing preserves that distinction directly in the shared `src/thermal/tsdb.rs` reader path.

### VRC 700 baseline safety net

See [startup and shutdown](../../lat.md/heating-control.md#startup-and-shutdown). Only an explicit trial start takes over; neither launch nor hand-back resumes a trial.

The [overnight strategy](../../lat.md/heating-control.md#overnight-strategy) does not switch the zone off.

### ΔT stabilisation contract

The outer loop only uses live flow-return ΔT when `RunDataStatuscode` contains both "Heating" and "Compressor" AND ΔT > 1.0°C. Otherwise falls back to `default_delta_t_c` (4.0°C). This prevents target_flow oscillation when compressor cycles off and flow ≈ return.

### Inner loop floor guard contract

When `Hc1HeatCurve < 0.25`, the inner loop halves its gain and doubles its deadband. This prevents hunting near the curve floor where each 0.01 curve ≈ 0.20°C flow change (verified by measurement).

### Tariff truth bridge

`src/octopus_tariff.rs` is the bridge from heatpump-analysis to Octopus account truth. It loads import tariff agreements from the account API, fetches half-hourly unit rates for each overlapping agreement, derives each agreement's cheapest import rate, and lets analysis price demand without hardcoded tariff snapshots.

`config.toml` now keeps only `tariff.battery_coverage`; current and historical unit rates are not stored in repo config.

### Config duplication

Radiator T50 values exist in both `config.toml` (used by `analysis.rs`) and `data/canonical/thermal_geometry.json` (used by `thermal/geometry.rs`). These must be kept in sync manually.

The adaptive-heating-mvp has its own baseline values in `model/adaptive-heating-mvp.toml` `[baseline]`. These must match the known-good VRC 700 settings documented in `docs/vrc700-settings-audit.md`.

### Thermal solver is compiled into the binary

Since Phase 1b, `adaptive-heating-mvp` calls `heatpump_analysis::thermal::bisect_mwt_for_room()` directly. This means `data/canonical/thermal_geometry.json` must be deployed alongside the binary on pi5data. The solver runs in <1ms on ARM. `model/control-table.json` is legacy and no longer loaded.

### Deployment workflow

See the [controller release procedure](../../lat.md/architecture.md#deployment-workflow); source sync is not a release.
