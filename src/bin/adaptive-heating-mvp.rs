#[path = "pilot/feedback.rs"]
mod feedback;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Json;
use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, Timelike, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use heatpump_analysis::octopus_tariff::CachedTariffWindows;
use postgres::{Client as PgClient, NoTls};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(name = "adaptive-heating-mvp")]
#[command(about = "Adaptive heating V2 — model-predictive control via VRC 700")]
struct Cli {
    #[arg(long, default_value = "model/adaptive-heating-mvp.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the V2 service
    Run,
    /// Verify/restore the heating baseline with the service stopped
    RestoreBaseline,
    /// Recover unfinished heating handback after the service has exited
    RecoverBaseline,
    /// Print current runtime snapshot (structured by default; use --human for operator view)
    Status {
        /// Human-oriented summary output
        #[arg(long)]
        human: bool,
    },
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    ebusd_host: String,
    ebusd_port: u16,
    postgres: PostgresConfig,
    http_bind: String,
    state_file: PathBuf,
    jsonl_log_file: PathBuf,
    /// Path to thermal_geometry.json (for live solver)
    #[serde(default = "default_geometry_path")]
    geometry_path: PathBuf,
    /// Where to cache the Octopus tariff window structure (JSON).
    /// Refreshed automatically when older than 12 hours.
    #[serde(default = "default_tariff_cache_path")]
    tariff_cache_path: PathBuf,
    control_every_seconds: u64,
    sample_every_seconds: u64,
    startup_grace_seconds: u64,
    baseline: Baseline,
    topics: Topics,
    dhw: DhwConfig,
    #[serde(default)]
    model: ModelConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PostgresConfig {
    conninfo_env: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Baseline {
    hc1_heat_curve: f64,
    z1_day_temp: f64,
    z1_night_temp: f64,
    hwc_temp_desired: f64,
    z1_op_mode: String,
    hwc_op_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Topics {
    leather_temp: String,
    aldora_temp: String,
    /// Multical T1: cylinder top / hot water outlet temperature
    #[serde(default = "default_dhw_t1_topic")]
    dhw_t1: String,
    /// Powerwall state of charge from energy-hub Tesla collector.
    #[serde(default = "default_tesla_soc_topic")]
    tesla_soc_pct: String,
    /// Powerwall instantaneous battery power (+ve = discharging into home).
    #[serde(default = "default_tesla_battery_power_topic")]
    tesla_battery_w: String,
    /// Whole-home demand at the Powerwall boundary.
    #[serde(default = "default_tesla_home_power_topic")]
    tesla_home_w: String,
    /// Explicit discretionary battery headroom signal from energy-hub.
    #[serde(default = "default_tesla_headroom_topic")]
    tesla_headroom_to_next_cosy_kwh: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DhwConfig {
    cosy_windows: Vec<TimeWindow>,
    /// Peak-rate windows (highest rate tier, e.g. 16:00–19:00 on Cosy).
    /// Populated at runtime from Octopus API; empty when not yet fetched.
    #[serde(default)]
    peak_windows: Vec<TimeWindow>,
    charge_trigger_c: f64,
    target_c: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TimeWindow {
    start: String,
    end: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelConfig {
    /// Heat curve formula exponent (default 1.25)
    #[serde(default = "default_exponent")]
    heat_curve_exponent: f64,
    /// Target leather temperature during waking hours
    #[serde(default = "default_target_leather")]
    target_leather_c: f64,
    /// VRC 700 setpoint — must match Z1NightTemp since we run in night mode
    #[serde(default = "default_setpoint")]
    setpoint_c: f64,
    /// Typical system ΔT (flow - return), used for MWT→flow conversion
    #[serde(default = "default_delta_t")]
    default_delta_t_c: f64,
    /// Minimum curve change before writing to eBUS (outer loop)
    #[serde(default = "default_curve_deadband")]
    curve_deadband: f64,
    /// Waking hours start (HH:MM)
    #[serde(default = "default_waking_start")]
    waking_start: String,
    /// Waking hours end (HH:MM)
    #[serde(default = "default_waking_end")]
    waking_end: String,
    /// Overnight curve (minimum, let house cool)
    #[serde(default = "default_overnight_curve")]
    overnight_curve: f64,
    /// Hours before waking to start heating (Phase 1 fixed, Phase 2 will calculate)
    #[serde(default = "default_preheat_hours")]
    preheat_hours: f64,
    /// Inner loop: proportional gain (curve units per °C error)
    #[serde(default = "default_inner_loop_gain")]
    inner_loop_gain: f64,
    /// Inner loop: deadband — no adjustment if |error| < this (°C)
    #[serde(default = "default_inner_loop_deadband")]
    inner_loop_deadband_c: f64,
    /// Inner loop: max curve step per tick
    #[serde(default = "default_inner_loop_max_step")]
    inner_loop_max_step: f64,
    /// Open-Meteo forecast URL
    #[serde(default = "default_forecast_url")]
    forecast_url: String,
    /// Forecast cache lifetime in seconds
    #[serde(default = "default_forecast_cache_secs")]
    forecast_cache_secs: u64,
}

fn default_exponent() -> f64 {
    1.25
}
fn default_target_leather() -> f64 {
    20.5
}
fn default_setpoint() -> f64 {
    19.0
} // Phase 1a: Z1NightTemp since Z1OpMode=night
fn default_delta_t() -> f64 {
    4.0
}
fn default_curve_deadband() -> f64 {
    0.05
}
fn default_waking_start() -> String {
    "07:00".to_string()
}
fn default_waking_end() -> String {
    "23:00".to_string()
}
fn default_overnight_curve() -> f64 {
    0.10
}
fn default_preheat_hours() -> f64 {
    3.0
}
fn default_inner_loop_gain() -> f64 {
    0.10
}
fn default_inner_loop_deadband() -> f64 {
    0.5
}
fn default_inner_loop_max_step() -> f64 {
    0.20
}
fn default_geometry_path() -> PathBuf {
    PathBuf::from("data/canonical/thermal_geometry.json")
}
fn default_dhw_t1_topic() -> String {
    "emon/multical/dhw_t1".to_string()
}
fn default_tesla_soc_topic() -> String {
    "emon/tesla/soc_pct".to_string()
}
fn default_tesla_battery_power_topic() -> String {
    "emon/tesla/battery_W".to_string()
}
fn default_tesla_home_power_topic() -> String {
    "emon/tesla/home_W".to_string()
}
fn default_tesla_headroom_topic() -> String {
    "emon/tesla/discretionary_headroom_to_next_cosy_kWh".to_string()
}
fn default_tariff_cache_path() -> PathBuf {
    dirs_or_fallback().join("tariff-windows.json")
}
fn dirs_or_fallback() -> PathBuf {
    // Prefer XDG state dir, fall back to ~/.local/state/<app>
    std::env::var("STATE_DIRECTORY")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/state/adaptive-heating-mvp"))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp/adaptive-heating-mvp"))
}
#[cfg(test)]
fn default_dhw_cosy_windows() -> Vec<TimeWindow> {
    // Fallback used only when the Octopus API is unreachable at startup.
    // Normally overridden at runtime from CachedTariffWindows.
    vec![
        TimeWindow {
            start: "04:00".to_string(),
            end: "07:00".to_string(),
        },
        TimeWindow {
            start: "13:00".to_string(),
            end: "16:00".to_string(),
        },
        TimeWindow {
            start: "22:00".to_string(),
            end: "23:59".to_string(),
        },
    ]
}
fn default_forecast_url() -> String {
    "https://api.open-meteo.com/v1/forecast?latitude=51.611&longitude=-0.108&hourly=temperature_2m,relative_humidity_2m,direct_radiation&forecast_hours=24&timezone=Europe/London".to_string()
}
fn default_forecast_cache_secs() -> u64 {
    3600
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            heat_curve_exponent: default_exponent(),
            target_leather_c: default_target_leather(),
            setpoint_c: default_setpoint(),
            default_delta_t_c: default_delta_t(),
            curve_deadband: default_curve_deadband(),
            waking_start: default_waking_start(),
            waking_end: default_waking_end(),
            overnight_curve: default_overnight_curve(),
            preheat_hours: default_preheat_hours(),
            inner_loop_gain: default_inner_loop_gain(),
            inner_loop_deadband_c: default_inner_loop_deadband(),
            inner_loop_max_step: default_inner_loop_max_step(),
            forecast_url: default_forecast_url(),
            forecast_cache_secs: default_forecast_cache_secs(),
        }
    }
}

// ---------------------------------------------------------------------------
// Weather forecast (Open-Meteo)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ForecastHour {
    time: String,
    temperature_c: f64,
    humidity_pct: f64,
    direct_radiation_w_m2: f64,
}

#[derive(Debug, Clone)]
struct ForecastCache {
    hours: Vec<ForecastHour>,
    fetched_at: Instant,
}

fn fetch_forecast(client: &Client, url: &str) -> Result<Vec<ForecastHour>> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()?
        .error_for_status()?;
    let body: serde_json::Value = resp.json()?;
    let times = body["hourly"]["time"]
        .as_array()
        .context("no hourly.time")?;
    let temps = body["hourly"]["temperature_2m"]
        .as_array()
        .context("no temperature_2m")?;
    let rhs = body["hourly"]["relative_humidity_2m"]
        .as_array()
        .context("no humidity")?;
    let rads = body["hourly"]["direct_radiation"]
        .as_array()
        .context("no radiation")?;

    let mut hours = Vec::new();
    for i in 0..times.len() {
        let Some((time, temperature_c, humidity_pct, direct_radiation_w_m2)) = (|| {
            let time = times[i].as_str()?;
            let _ = NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M").ok()?;
            let temp = temps.get(i)?.as_f64()?;
            let rh = rhs.get(i)?.as_f64()?;
            let rad = rads.get(i)?.as_f64()?;
            ((-35.0..=45.0).contains(&temp)
                && (0.0..=100.0).contains(&rh)
                && (0.0..=1400.0).contains(&rad))
            .then_some((time, temp, rh, rad))
        })() else {
            continue;
        };
        hours.push(ForecastHour {
            time: time.into(),
            temperature_c,
            humidity_pct,
            direct_radiation_w_m2,
        });
    }
    Ok(hours)
}

/// Convert Open-Meteo direct_radiation (horizontal, W/m²) to approximate
/// SW vertical irradiance. Factor ~0.7 for UK latitude in heating season.
fn horizontal_to_sw_vertical(direct_rad: f64) -> f64 {
    (direct_rad * 0.7).max(0.0)
}

// ---------------------------------------------------------------------------
// Heat curve formula
// ---------------------------------------------------------------------------

/// Inverse: target_flow + outside → required curve
fn curve_for_flow(target_flow: f64, setpoint: f64, outside: f64, exponent: f64) -> f64 {
    let delta = (setpoint - outside).max(0.01);
    let curve = (target_flow - setpoint) / delta.powf(exponent);
    curve.max(CURVE_FLOOR)
}

/// VRC 700 effective minimum heat curve value
const CURVE_FLOOR: f64 = 0.10;
/// VRC 700 maximum practical curve
const CURVE_CEILING: f64 = 4.00;
/// Warn if curve exceeds this
const CURVE_WARN_THRESHOLD: f64 = 1.50;
/// Near the VRC setpoint the inverse heat-curve formula becomes ill-conditioned.
/// In that warm low-load region, a tiny outside-temperature gap can imply a
/// very high curve for a modest target flow. Seed the known-safe baseline curve
/// and suppress inner-loop flow chasing instead.
const WARM_END_FORMULA_DISABLE_MARGIN_C: f64 = 5.0;
const WARM_END_LOW_LOAD_MAX_FLOW_C: f64 = 28.5;

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn clamp_curve(v: f64) -> f64 {
    v.clamp(CURVE_FLOOR, CURVE_CEILING)
}

fn should_defer_outer_curve_reset(
    current_curve: f64,
    target_curve: f64,
    target_flow: f64,
    flow_desired: Option<f64>,
    deadband_c: f64,
) -> bool {
    let fd = match flow_desired {
        Some(v) if v >= 1.0 => v,
        _ => return false,
    };

    target_curve < current_curve && fd < (target_flow - deadband_c)
}

// ---------------------------------------------------------------------------
// Runtime state & online error correction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Occupied,
    ShortAbsence,
    AwayUntil,
    Disabled,
    MonitorOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeState {
    /// Durable write-ahead marker: a crash may leave the VRC under adaptive control.
    #[serde(default)]
    needs_handback: bool,
    #[serde(default)]
    verified_at: Option<DateTime<Utc>>,
    /// Never trusted across a restart or a mode transition.
    #[serde(skip)]
    target_deadline: Option<Instant>,
    mode: Mode,
    away_until: Option<DateTime<Utc>>,
    last_reason: String,
    /// Phase 1a: target flow temp set by outer loop, consumed by inner loop
    #[serde(default)]
    target_flow_c: Option<f64>,
    /// Last outside temp used for model calculation
    #[serde(default)]
    last_calc_outside_c: Option<f64>,
    /// True when Z1OpMode=off for coast (needs restore to night before heating)
    #[serde(default)]
    heating_off: bool,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            mode: Mode::Disabled,
            needs_handback: false,
            verified_at: None,
            target_deadline: None,
            away_until: None,
            last_reason: "default startup".to_string(),
            target_flow_c: None,
            last_calc_outside_c: None,
            heating_off: false,
        }
    }
}

impl Mode {
    fn is_active(self) -> bool {
        matches!(self, Self::Occupied | Self::ShortAbsence | Self::AwayUntil)
    }
}

impl RuntimeState {
    fn clear_target(&mut self) {
        self.target_flow_c = None;
        self.target_deadline = None;
    }

    fn inner_target(&self, now: Instant) -> Option<f64> {
        self.target_flow_c.filter(|v| {
            self.mode.is_active()
                && !self.heating_off
                && valid_target_flow(*v)
                && self.target_deadline.is_some_and(|deadline| now < deadline)
        })
    }

    fn recovery_required(&self) -> bool {
        self.needs_handback || self.mode.is_active() || self.heating_off
    }
}

#[derive(Debug, Clone, Serialize)]
struct StatusResponse {
    mode: Mode,
    away_until: Option<DateTime<Utc>>,
    last_reason: String,
    target_flow_c: Option<f64>,
    handback_pending: bool,
    verified_at: Option<DateTime<Utc>>,
    write_scope: &'static str,
}

impl From<&RuntimeState> for StatusResponse {
    fn from(state: &RuntimeState) -> Self {
        Self {
            mode: state.mode,
            away_until: state.away_until,
            last_reason: state.last_reason.clone(),
            target_flow_c: state.inner_target(Instant::now()),
            handback_pending: !state.mode.is_active() && state.recovery_required(),
            verified_at: state.verified_at,
            write_scope: "heating_only",
        }
    }
}

#[derive(Debug, Serialize)]
struct StatusSnapshot {
    runtime: RuntimeState,
    service: StatusService,
    heating: StatusHeating,
    dhw: StatusDhw,
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct StatusService {
    state_file: String,
    jsonl_log_file: String,
}

#[derive(Debug, Serialize)]
struct StatusHeating {
    current_curve: Option<f64>,
    target_flow_c: Option<f64>,
    actual_flow_desired_c: Option<f64>,
    actual_flow_c: Option<f64>,
    return_c: Option<f64>,
    outside_c: Option<f64>,
    leather_c: Option<f64>,
    aldora_c: Option<f64>,
    run_status: Option<String>,
}

#[derive(Debug, Serialize)]
struct StatusDhw {
    t1_c: Option<f64>,
    hwc_storage_c: Option<f64>,
    battery_soc_pct: Option<f64>,
    battery_power_w: Option<f64>,
    battery_home_w: Option<f64>,
    battery_headroom_to_next_cosy_kwh: Option<f64>,
    target_c: f64,
    trigger_c: f64,
    likely_active: bool,
}

#[derive(Debug, Deserialize)]
struct AwayRequest {
    return_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct ServiceState {
    config: Config,
    runtime: Arc<Mutex<RuntimeState>>,
    stopping: Arc<AtomicBool>,
    ready_at: Instant,
}

// ---------------------------------------------------------------------------
// Decision log
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct DecisionLog {
    ts: DateTime<Utc>,
    mode: Mode,
    tariff_period: String,
    leather_temp_c: Option<f64>,
    aldora_temp_c: Option<f64>,
    outside_temp_c: Option<f64>,
    hwc_storage_temp_c: Option<f64>,
    /// Multical T1: actual hot water outlet temperature at cylinder top
    dhw_t1_c: Option<f64>,
    hwc_mode: Option<String>,
    battery_soc_pct: Option<f64>,
    battery_power_w: Option<f64>,
    battery_home_w: Option<f64>,
    battery_headroom_to_next_cosy_kwh: Option<f64>,
    battery_adequate_to_next_cosy: Option<bool>,
    run_status: Option<String>,
    compressor_util: Option<f64>,
    elec_consumption_w: Option<f64>,
    yield_power_kw: Option<f64>,
    flow_desired_c: Option<f64>,
    flow_actual_c: Option<f64>,
    return_actual_c: Option<f64>,
    curve_before: Option<f64>,
    curve_after: Option<f64>,
    // V2 model fields (outer loop)
    target_flow_c: Option<f64>,
    forecast_outside_c: Option<f64>,
    forecast_solar_w_m2: Option<f64>,
    model_required_mwt: Option<f64>,
    model_required_flow: Option<f64>,
    model_required_curve: Option<f64>,
    action: String,
    reason: String,
    write_results: Vec<String>,
}

#[derive(Debug, Clone)]
struct DecisionWriteRow {
    ts: DateTime<Utc>,
    mode: String,
    action: String,
    tariff: String,
    leather_temp_c: Option<f64>,
    aldora_temp_c: Option<f64>,
    outside_temp_c: Option<f64>,
    hwc_storage_temp_c: Option<f64>,
    dhw_t1_c: Option<f64>,
    battery_soc_pct: Option<f64>,
    battery_power_w: Option<f64>,
    battery_home_w: Option<f64>,
    battery_headroom_to_next_cosy_kwh: Option<f64>,
    battery_adequate_to_next_cosy: Option<f64>,
    compressor_util: Option<f64>,
    elec_consumption_w: Option<f64>,
    yield_power_kw: Option<f64>,
    flow_desired_c: Option<f64>,
    flow_actual_c: Option<f64>,
    return_actual_c: Option<f64>,
    curve_before: Option<f64>,
    curve_after: Option<f64>,
    target_flow_c: Option<f64>,
    forecast_outside_c: Option<f64>,
    forecast_solar_w_m2: Option<f64>,
    model_required_mwt: Option<f64>,
    model_required_flow: Option<f64>,
    model_required_curve: Option<f64>,
}

fn decision_write_row(entry: &DecisionLog) -> DecisionWriteRow {
    DecisionWriteRow {
        ts: entry
            .ts
            .with_nanosecond(0)
            .expect("truncate decision timestamp to whole seconds"),
        mode: format!("{:?}", entry.mode).to_lowercase(),
        action: entry.action.replace(' ', "_"),
        tariff: entry.tariff_period.replace(' ', "_"),
        leather_temp_c: entry.leather_temp_c,
        aldora_temp_c: entry.aldora_temp_c,
        outside_temp_c: entry.outside_temp_c,
        hwc_storage_temp_c: entry.hwc_storage_temp_c,
        dhw_t1_c: entry.dhw_t1_c,
        battery_soc_pct: entry.battery_soc_pct,
        battery_power_w: entry.battery_power_w,
        battery_home_w: entry.battery_home_w,
        battery_headroom_to_next_cosy_kwh: entry.battery_headroom_to_next_cosy_kwh,
        battery_adequate_to_next_cosy: entry.battery_adequate_to_next_cosy.map(|v| {
            if v {
                1.0
            } else {
                0.0
            }
        }),
        compressor_util: entry.compressor_util,
        elec_consumption_w: entry.elec_consumption_w,
        yield_power_kw: entry.yield_power_kw,
        flow_desired_c: entry.flow_desired_c,
        flow_actual_c: entry.flow_actual_c,
        return_actual_c: entry.return_actual_c,
        curve_before: entry.curve_before,
        curve_after: entry.curve_after,
        target_flow_c: entry.target_flow_c,
        forecast_outside_c: entry.forecast_outside_c,
        forecast_solar_w_m2: entry.forecast_solar_w_m2,
        model_required_mwt: entry.model_required_mwt,
        model_required_flow: entry.model_required_flow,
        model_required_curve: entry.model_required_curve,
    }
}

// ---------------------------------------------------------------------------
// Config helpers
// ---------------------------------------------------------------------------

#[cfg(test)]
fn default_config() -> Config {
    Config {
        ebusd_host: "127.0.0.1".to_string(),
        ebusd_port: 8888,
        postgres: PostgresConfig {
            conninfo_env: "TIMESCALEDB_CONNINFO".to_string(),
        },
        http_bind: "0.0.0.0:3031".to_string(),
        state_file: PathBuf::from("/home/jack/.local/state/adaptive-heating-mvp/state.toml"),
        jsonl_log_file: PathBuf::from("/home/jack/.local/state/adaptive-heating-mvp/actions.jsonl"),
        geometry_path: default_geometry_path(),
        control_every_seconds: 900,
        sample_every_seconds: 60,
        startup_grace_seconds: 120,
        baseline: Baseline {
            hc1_heat_curve: 0.55,
            z1_day_temp: 21.0,
            z1_night_temp: 19.0,
            hwc_temp_desired: 45.0,
            z1_op_mode: "auto".to_string(),
            hwc_op_mode: "auto".to_string(),
        },
        topics: Topics {
            leather_temp: "emon/emonth2_23/temperature".to_string(),
            aldora_temp: "zigbee2mqtt/aldora_temp_humid".to_string(),
            dhw_t1: default_dhw_t1_topic(),
            tesla_soc_pct: default_tesla_soc_topic(),
            tesla_battery_w: default_tesla_battery_power_topic(),
            tesla_home_w: default_tesla_home_power_topic(),
            tesla_headroom_to_next_cosy_kwh: default_tesla_headroom_topic(),
        },
        dhw: DhwConfig {
            cosy_windows: default_dhw_cosy_windows(),
            peak_windows: Vec::new(),
            charge_trigger_c: 40.0,
            target_c: 45.0,
        },
        tariff_cache_path: default_tariff_cache_path(),
        model: ModelConfig::default(),
    }
}

fn load_config(path: &Path) -> Result<Config> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read controller config {}", path.display()))?;
    toml::from_str(&raw).with_context(|| format!("parse controller config {}", path.display()))
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn load_runtime_state(path: &Path) -> Result<RuntimeState> {
    // Missing state is passive. Unreadable/corrupt state fails closed.
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RuntimeState::default());
        }
        Err(error) => return Err(error).context("read controller state"),
    };
    let mut state: RuntimeState = toml::from_str(&raw).context("decode controller state")?;
    state.clear_target();
    Ok(state)
}

fn save_runtime_state(path: &Path, state: &RuntimeState) -> Result<()> {
    ensure_parent(path)?;
    // Under the process writer lock; never truncate the recovery marker in place.
    let tmp = path.with_extension("toml.next");
    let mut file = File::create(&tmp)?;
    file.write_all(toml::to_string_pretty(state)?.as_bytes())?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    File::open(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .sync_all()?;
    Ok(())
}

// Use a separate inode: the state file itself is atomically replaced.
fn lock_controller(config: &Config) -> Result<File> {
    let path = config.state_file.with_extension("writer.lock");
    ensure_parent(&path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    file.try_lock().with_context(|| {
        format!(
            "cannot acquire {}: for a running service use POST /mode/disabled",
            path.display()
        )
    })?;
    Ok(file)
}

fn resolve_postgres_conninfo(config: &Config) -> Result<String> {
    std::env::var(&config.postgres.conninfo_env).map_err(|_| {
        anyhow!(
            "missing postgres conninfo env {}",
            config.postgres.conninfo_env
        )
    })
}

fn pg_client(conninfo: &str) -> Result<PgClient> {
    let mut config: postgres::Config = conninfo.parse().context("parse postgres conninfo")?;
    config.connect_timeout(Duration::from_secs(3));
    let options = format!(
        "{} -c statement_timeout=5000",
        config.get_options().unwrap_or("")
    );
    config.options(&options);
    config.connect(NoTls).context("connect postgres")
}

fn quoted_identifier(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LatestTopicPgRoute<'a> {
    ZigbeeTemperature { device: &'a str },
    EmonthColumn { column: &'a str },
    TeslaColumn { column: &'a str },
    MulticalColumn { column: &'a str },
}

fn latest_topic_field(topic: &str) -> &'static str {
    if topic == "emon/emonth2_23/temperature" {
        "value"
    } else {
        "temperature"
    }
}

fn latest_topic_pg_route(topic: &str) -> Option<LatestTopicPgRoute<'_>> {
    if let Some(device) = topic.strip_prefix("zigbee2mqtt/") {
        return Some(LatestTopicPgRoute::ZigbeeTemperature { device });
    }
    if let Some(column) = topic.strip_prefix("emon/tesla/") {
        return Some(LatestTopicPgRoute::TeslaColumn { column });
    }
    if let Some(column) = topic.strip_prefix("emon/multical/") {
        let column = if column == "dhw_volume_V1" {
            "dhw_volume_v1"
        } else {
            column
        };
        return Some(LatestTopicPgRoute::MulticalColumn { column });
    }
    if topic == "emon/emonth2_23/temperature" {
        return Some(LatestTopicPgRoute::EmonthColumn {
            column: "temperature",
        });
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(test)]
enum LatestMeasurementPgRoute<'a> {
    MulticalColumn { column: &'a str },
    EbusdPollValue { field: &'a str },
    DirectTableColumn { table: &'a str, column: &'a str },
}

#[cfg(test)]
fn latest_measurement_pg_route<'a>(
    measurement: &'a str,
    field: &'a str,
) -> LatestMeasurementPgRoute<'a> {
    match measurement {
        "emon" if field.starts_with("dhw_") => LatestMeasurementPgRoute::MulticalColumn {
            column: if field == "dhw_volume_V1" {
                "dhw_volume_v1"
            } else {
                field
            },
        },
        "ebusd_poll" => LatestMeasurementPgRoute::EbusdPollValue { field },
        table => LatestMeasurementPgRoute::DirectTableColumn {
            table,
            column: field,
        },
    }
}

fn lookback_cutoff(lookback: &str) -> Result<DateTime<Utc>> {
    let value = lookback
        .strip_prefix('-')
        .ok_or_else(|| anyhow!("unsupported lookback format: {lookback}"))?;
    let (amount, unit) = value.split_at(value.len().saturating_sub(1));
    let amount: i64 = amount
        .parse()
        .with_context(|| format!("parse lookback amount from {lookback}"))?;
    let delta = match unit {
        "m" => chrono::TimeDelta::minutes(amount),
        "h" => chrono::TimeDelta::hours(amount),
        "d" => chrono::TimeDelta::days(amount),
        _ => return Err(anyhow!("unsupported lookback unit in {lookback}")),
    };
    Ok(Utc::now() - delta)
}

// ---------------------------------------------------------------------------
// eBUS communication
// ---------------------------------------------------------------------------

// Keep the raw command transport private. The only production wire-write API
// takes one of these three space-heating settings; there is no generic writer.
mod ebus {
    use super::*;

    const IO_TIMEOUT: Duration = Duration::from_secs(3);

    #[derive(Debug, Clone, Copy)]
    pub(super) enum ZoneMode {
        Auto,
        Night,
        Off,
    }

    #[derive(Debug, Clone, Copy)]
    pub(super) enum MinFlow {
        Adaptive,
        Baseline,
    }

    #[derive(Debug, Clone, Copy)]
    pub(super) enum Setting {
        Curve(f64),
        Zone(ZoneMode),
        MinFlow(MinFlow),
    }

    impl Setting {
        pub(super) fn fields(self) -> Result<(&'static str, String)> {
            let (reg, value) = match self {
                Self::Curve(curve) => {
                    ensure!(valid_curve(curve), "invalid heating curve {curve}");
                    ("Hc1HeatCurve", format!("{curve:.2}"))
                }
                Self::Zone(mode) => (
                    "Z1OpMode",
                    match mode {
                        ZoneMode::Auto => "auto",
                        ZoneMode::Night => "night",
                        ZoneMode::Off => "off",
                    }
                    .into(),
                ),
                Self::MinFlow(mode) => (
                    "Hc1MinFlowTempDesired",
                    match mode {
                        MinFlow::Adaptive => "19",
                        MinFlow::Baseline => "20",
                    }
                    .into(),
                ),
            };
            Ok((reg, value))
        }

        fn matches(self, current: &str, expected: &str) -> Result<bool> {
            match self {
                Self::Curve(_) | Self::MinFlow(_) => {
                    let current: f64 = current.parse().context("invalid numeric eBUS readback")?;
                    let valid = match self {
                        Self::Curve(_) => valid_curve(current),
                        _ => (0.0..=45.0).contains(&current),
                    };
                    ensure!(valid, "out-of-range eBUS readback {current}");
                    Ok((current - expected.parse::<f64>()?).abs() < 0.005)
                }
                Self::Zone(_) => {
                    ensure!(
                        matches!(current, "off" | "auto" | "day" | "night"),
                        "invalid zone mode readback {current:?}"
                    );
                    Ok(current == expected)
                }
            }
        }

        // A forced read is required even when the current value already matches.
        // Never send a blind write after a missing or invalid pre-read.
        pub(super) fn ensure(self, config: &Config) -> Result<String> {
            self.ensure_before(config, None)
        }

        pub(super) fn ensure_before(
            self,
            config: &Config,
            deadline: Option<Instant>,
        ) -> Result<String> {
            let (reg, value) = self.fields()?;
            let read = || read(config, "700", reg).with_context(|| format!("read {reg}"));
            if self
                .matches(&read()?, &value)
                .with_context(|| format!("read {reg}"))?
            {
                return Ok(format!("{reg}={value} (verified, unchanged)"));
            }
            ensure!(
                deadline.is_none_or(|deadline| Instant::now() < deadline),
                "control inputs expired before writing {reg}"
            );
            let reply = command(config, &format!("write -c 700 {reg} {value}"), deadline)
                .with_context(|| format!("write {reg}={value}"))?;
            ensure!(
                reply == "done",
                "write {reg}={value}: unexpected acknowledgement {reply:?}"
            );
            let actual = read()?;
            ensure!(
                self.matches(&actual, &value)
                    .with_context(|| format!("verify {reg}"))?,
                "verify {reg}: expected {value}, got {actual:?}"
            );
            Ok(format!("{reg}={value} (verified, written)"))
        }

        pub(super) fn verify(self, config: &Config) -> Result<()> {
            let (reg, value) = self.fields()?;
            let actual = read(config, "700", reg).with_context(|| format!("read {reg}"))?;
            ensure!(
                self.matches(&actual, &value)
                    .with_context(|| format!("verify {reg}"))?,
                "verify {reg}: expected {value}, got {actual:?}"
            );
            Ok(())
        }
    }

    fn command(config: &Config, cmd: &str, deadline: Option<Instant>) -> Result<String> {
        let socket = (config.ebusd_host.as_str(), config.ebusd_port)
            .to_socket_addrs()?
            .next()
            .context("could not resolve ebusd address")?;
        let mut stream = TcpStream::connect_timeout(&socket, IO_TIMEOUT)?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        ensure!(
            deadline.is_none_or(|deadline| Instant::now() < deadline),
            "control inputs expired while opening eBUS connection"
        );
        stream.write_all(format!("{cmd}\n").as_bytes())?;
        stream.shutdown(Shutdown::Write)?;

        let deadline = Instant::now() + IO_TIMEOUT;
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "incomplete ebusd reply");
            stream.set_read_timeout(Some(remaining))?;
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..n]);
            ensure!(bytes.len() <= 4096, "oversized ebusd reply");
        }
        let reply = std::str::from_utf8(&bytes)?.trim();
        ensure!(
            !reply.is_empty()
                && reply.lines().count() == 1
                && !reply.to_ascii_uppercase().starts_with("ERR"),
            "invalid ebusd reply {reply:?}"
        );
        Ok(reply.into())
    }

    pub(super) fn read(
        config: &Config,
        circuit: &'static str,
        reg: &'static str,
    ) -> Result<String> {
        ensure!(
            matches!(circuit, "700" | "hmu")
                && !reg.is_empty()
                && reg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid eBUS read address"
        );
        command(config, &format!("read -f -c {circuit} {reg}"), None)
    }
}

use ebus::{read as ebusd_read, MinFlow, Setting, ZoneMode};

fn parse_f64(s: Result<String>) -> Option<f64> {
    s.ok()?.trim().parse::<f64>().ok().filter(|x| x.is_finite())
}

fn valid_curve(value: f64) -> bool {
    // The on-wire value is a float and ebusd may print more than two decimals.
    (CURVE_FLOOR - 0.0001..=CURVE_CEILING + 0.0001).contains(&value)
}

fn valid_target_flow(value: f64) -> bool {
    (19.0..=45.0).contains(&value)
}

fn heating_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some(
            "Standby"
                | "Heating_Compressor_active"
                | "Heating_Compressor_blocked"
                | "Heating_Compressor_shutdown"
                | "Heating_Overrun"
                | "Heating_Prerun"
        )
    )
}

fn plausible_outdoors(v: f64) -> bool {
    (-35.0..=45.0).contains(&v) && (v == 0.0 || v.abs() >= f64::from(f32::MIN_POSITIVE))
}

fn outside_temperature(config: &Config) -> Option<f64> {
    parse_f64(ebusd_read(config, "700", "DisplayedOutsideTemp")).filter(|v| plausible_outdoors(*v))
}

fn control_status(config: &Config) -> Result<String> {
    let status = ebusd_read(config, "hmu", "RunDataStatuscode")?;
    if !heating_status(Some(&status)) {
        return Ok(status); // known busy or unrecognised: never authorises heating
    }
    // On 29 Nov the pump entered DHW minutes before compressor status did.
    let reply = ebusd_read(config, "hmu", "Status01")?;
    let fields: Vec<_> = reply.split(';').map(str::trim).collect();
    ensure!(
        fields.len() == 6
            && fields[..5]
                .iter()
                .all(|v| *v == "-" || v.parse::<f64>().is_ok_and(f64::is_finite)),
        "invalid pump status: {reply:?}"
    );
    match fields[5] {
        "hwc" => Ok("Warm_Water_pump_active".into()),
        "off" | "on" | "overrun" => Ok(status),
        _ => anyhow::bail!("unknown pump state: {reply:?}"),
    }
}

// ---------------------------------------------------------------------------
// Latest-value PostgreSQL queries
// ---------------------------------------------------------------------------

fn query_latest_topic_value(
    _client: &Client,
    config: &Config,
    topic: &str,
    _field: &str,
    lookback: &str,
) -> Result<Option<f64>> {
    let conninfo = resolve_postgres_conninfo(config)?;
    query_latest_topic_value_pg(&conninfo, topic, lookback)
}

fn query_latest_topic_value_pg(conninfo: &str, topic: &str, lookback: &str) -> Result<Option<f64>> {
    let cutoff = lookback_cutoff(lookback)?;
    let route = latest_topic_pg_route(topic)
        .ok_or_else(|| anyhow!("unsupported PostgreSQL topic route for {topic}"))?;
    let mut pg = pg_client(conninfo)?;

    match route {
        LatestTopicPgRoute::ZigbeeTemperature { device } => pg
            .query_opt(
                "SELECT temperature FROM zigbee WHERE device = $1 AND time >= $2 AND temperature IS NOT NULL ORDER BY time DESC LIMIT 1",
                &[&device, &cutoff],
            )
            .map(|row| row.map(|r| r.get::<_, f64>(0)))
            .context("query zigbee topic latest value"),
        LatestTopicPgRoute::EmonthColumn { column } => {
            let sql = format!(
                "SELECT {column} FROM emonth WHERE time >= $1 AND {column} IS NOT NULL ORDER BY time DESC LIMIT 1",
                column = quoted_identifier(column)
            );
            pg.query_opt(&sql, &[&cutoff])
                .map(|row| row.map(|r| r.get::<_, f64>(0)))
                .context("query emonth topic latest value")
        }
        LatestTopicPgRoute::TeslaColumn { column } => {
            let sql = format!(
                "SELECT {column} FROM tesla WHERE time >= $1 AND {column} IS NOT NULL ORDER BY time DESC LIMIT 1",
                column = quoted_identifier(column)
            );
            pg.query_opt(&sql, &[&cutoff])
                .map(|row| row.map(|r| r.get::<_, f64>(0)))
                .with_context(|| format!("query tesla topic {topic} latest value"))
        }
        LatestTopicPgRoute::MulticalColumn { column } => {
            let sql = format!(
                "SELECT {column} FROM multical WHERE time >= $1 AND {column} IS NOT NULL ORDER BY time DESC LIMIT 1",
                column = quoted_identifier(column)
            );
            pg.query_opt(&sql, &[&cutoff])
                .map(|row| row.map(|r| r.get::<_, f64>(0)))
                .with_context(|| format!("query multical topic {topic} latest value"))
        }
    }
}

fn query_latest_room_temp(client: &Client, config: &Config, topic: &str) -> Result<Option<f64>> {
    query_latest_topic_value(client, config, topic, latest_topic_field(topic), "-2h")
}

const ROOM_MAX_AGE: Duration = Duration::from_secs(30 * 60);
const SAMPLE_MAX_AGE: Duration = Duration::from_secs(45);

#[derive(Clone, Copy)]
struct RoomSample {
    time: DateTime<Utc>,
    temperature: f64,
}

impl RoomSample {
    fn remaining(self, now: DateTime<Utc>) -> Option<Duration> {
        if !(5.0..=40.0).contains(&self.temperature) {
            return None;
        }
        let age = (now - self.time).to_std().ok()?;
        ROOM_MAX_AGE.checked_sub(age).filter(|ttl| !ttl.is_zero())
    }
}

fn control_room_sample(config: &Config) -> Result<RoomSample> {
    let topic = &config.topics.leather_temp;
    let route = latest_topic_pg_route(topic).context("unsupported Leather topic")?;
    let conninfo = resolve_postgres_conninfo(config)?;
    let mut pg = pg_client(&conninfo)?;
    let cutoff = Utc::now() - chrono::TimeDelta::from_std(ROOM_MAX_AGE)?;
    // Do not skip a latest NULL/invalid sample in favour of an older one.
    let row = match route {
        LatestTopicPgRoute::ZigbeeTemperature { device } => pg.query_opt(
            "SELECT time, temperature FROM zigbee WHERE device = $1 AND time >= $2
             ORDER BY time DESC, (temperature IS NULL) DESC LIMIT 1",
            &[&device, &cutoff],
        ),
        LatestTopicPgRoute::EmonthColumn { column } => {
            let column = quoted_identifier(column);
            pg.query_opt(
                &format!(
                    "SELECT time, {column} FROM emonth WHERE time >= $1
                 ORDER BY time DESC, ({column} IS NULL) DESC LIMIT 1"
                ),
                &[&cutoff],
            )
        }
        _ => anyhow::bail!("invalid Leather temperature source {topic}"),
    }
    .context("read Leather temperature")?
    .context("no recent Leather sample")?;
    let sample = RoomSample {
        time: row.try_get(0)?,
        temperature: row
            .try_get::<_, Option<f64>>(1)?
            .context("missing Leather temperature")?,
    };
    ensure!(
        sample.remaining(Utc::now()).is_some(),
        "invalid or stale Leather sample"
    );
    Ok(sample)
}

/// Query latest DHW T1 (cylinder top) from TimescaleDB Multical data.
/// Uses the emon-style value-field semantics, not zigbee temperature routing.
fn query_latest_dhw_t1(client: &Client, config: &Config) -> Result<Option<f64>> {
    query_latest_topic_value(client, config, &config.topics.dhw_t1, "value", "-2h")
}

// A NULL row explicitly revokes trust; never skip it in favour of an older value.
#[cfg(test)]
fn query_latest_dhw_remaining_pg(pg: &mut PgClient, cutoff: DateTime<Utc>) -> Result<Option<f64>> {
    let row = pg
        .query_opt(
            "SELECT remaining_litres FROM dhw WHERE time >= $1
             ORDER BY time DESC, (remaining_litres IS NULL) DESC LIMIT 1",
            &[&cutoff],
        )
        .context("query latest dhw.remaining_litres row")?;
    let litres = row
        .map(|r| r.try_get::<_, Option<f64>>(0))
        .transpose()
        .context("decode latest dhw.remaining_litres row")?
        .flatten();
    Ok(valid_remaining_litres(litres))
}

#[cfg(test)]
fn valid_remaining_litres(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && *v >= 0.0)
}

// ---------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------

fn write_jsonl(path: &Path, entry: &DecisionLog) -> Result<()> {
    ensure_parent(path)?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, entry)?;
    file.write_all(b"\n")?;
    Ok(())
}

fn write_postgres_decision_with_client(pg: &mut PgClient, entry: &DecisionLog) -> Result<()> {
    let row = decision_write_row(entry);

    pg.execute(
        "INSERT INTO adaptive_heating_mvp (
            time, mode, action, tariff,
            leather_temp_c, aldora_temp_c, outside_temp_c,
            hwc_storage_temp_c, dhw_t1_c,
            battery_soc_pct, battery_power_w, battery_home_w,
            \"battery_headroom_to_next_cosy_kwh\", battery_adequate_to_next_cosy,
            compressor_util, elec_consumption_w, yield_power_kw,
            flow_desired_c, flow_actual_c, return_actual_c,
            curve_before, curve_after, target_flow_c,
            forecast_outside_c, forecast_solar_w_m2,
            model_required_mwt, model_required_flow, model_required_curve
        ) VALUES (
            $1, $2, $3, $4,
            $5, $6, $7,
            $8, $9,
            $10, $11, $12,
            $13, $14,
            $15, $16, $17,
            $18, $19, $20,
            $21, $22, $23,
            $24, $25,
            $26, $27, $28
        )",
        &[
            &row.ts,
            &row.mode,
            &row.action,
            &row.tariff,
            &row.leather_temp_c,
            &row.aldora_temp_c,
            &row.outside_temp_c,
            &row.hwc_storage_temp_c,
            &row.dhw_t1_c,
            &row.battery_soc_pct,
            &row.battery_power_w,
            &row.battery_home_w,
            &row.battery_headroom_to_next_cosy_kwh,
            &row.battery_adequate_to_next_cosy,
            &row.compressor_util,
            &row.elec_consumption_w,
            &row.yield_power_kw,
            &row.flow_desired_c,
            &row.flow_actual_c,
            &row.return_actual_c,
            &row.curve_before,
            &row.curve_after,
            &row.target_flow_c,
            &row.forecast_outside_c,
            &row.forecast_solar_w_m2,
            &row.model_required_mwt,
            &row.model_required_flow,
            &row.model_required_curve,
        ],
    )
    .context("insert adaptive_heating_mvp row")?;
    Ok(())
}

fn write_postgres_decision(conninfo: &str, entry: &DecisionLog) -> Result<()> {
    let mut pg = pg_client(conninfo)?;
    write_postgres_decision_with_client(&mut pg, entry)
}

fn write_decision_log(_client: &Client, config: &Config, entry: &DecisionLog) -> Result<()> {
    let conninfo =
        resolve_postgres_conninfo(config).context("resolve postgres decision log conninfo")?;
    write_postgres_decision(&conninfo, entry).context("postgres decision log")
}

// ---------------------------------------------------------------------------
// Time helpers
// ---------------------------------------------------------------------------

fn parse_time(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M").ok()
}

fn normalize_window_end_for_runtime(end: &str) -> String {
    if end == "00:00" {
        "23:59".to_string()
    } else {
        end.to_string()
    }
}

fn normalized_time_window_for_runtime(window: &TimeWindow) -> TimeWindow {
    TimeWindow {
        start: window.start.clone(),
        end: normalize_window_end_for_runtime(&window.end),
    }
}

fn within_window(now: NaiveTime, window: &TimeWindow) -> bool {
    let normalized = normalized_time_window_for_runtime(window);
    match (parse_time(&normalized.start), parse_time(&normalized.end)) {
        (Some(s), Some(e)) => now >= s && now <= e,
        _ => false,
    }
}

fn sorted_cosy_windows(config: &Config) -> Vec<TimeWindow> {
    let mut windows = config
        .dhw
        .cosy_windows
        .iter()
        .map(normalized_time_window_for_runtime)
        .collect::<Vec<_>>();
    windows.sort_by_key(|window| parse_time(&window.start));
    windows
}

fn is_waking_hours(model: &ModelConfig, now: NaiveTime) -> bool {
    match (
        parse_time(&model.waking_start),
        parse_time(&model.waking_end),
    ) {
        (Some(s), Some(e)) => now >= s && now < e,
        _ => true, // default to always waking if parse fails
    }
}

/// Classify current tariff period for logging/observability.
/// All window times come from the API-derived config (Cosy + peak).
fn classify_tariff_period(config: &Config, now: NaiveTime) -> String {
    let cosy = sorted_cosy_windows(config);
    for (idx, window) in cosy.iter().enumerate() {
        if within_window(now, window) {
            return match idx {
                0 => "cosy_morning",
                1 => "cosy_afternoon",
                2 => "cosy_evening",
                _ => "cosy",
            }
            .to_string();
        }
    }
    // Check peak windows (highest-rate tier, e.g. 16:00–19:00 on Cosy tariff)
    let mut peak: Vec<&TimeWindow> = config.dhw.peak_windows.iter().collect();
    peak.sort_by_key(|w| parse_time(&w.start));
    for window in &peak {
        if within_window(now, window) {
            return "peak".to_string();
        }
    }
    "standard".to_string()
}

fn hours_until_time(now: NaiveTime, target: NaiveTime) -> f64 {
    let now_minutes = now.hour() as f64 * 60.0 + now.minute() as f64;
    let target_minutes = target.hour() as f64 * 60.0 + target.minute() as f64;
    if target_minutes >= now_minutes {
        (target_minutes - now_minutes) / 60.0
    } else {
        (1440.0 - now_minutes + target_minutes) / 60.0
    }
}

// Handback changes only the three registers owned by adaptive space heating.
// Put the zone back in timer-driven auto even if a different register fails.
fn restore_baseline(config: &Config) -> Result<Vec<String>> {
    let mut results = Vec::new();
    let mut failures = Vec::new();
    for setting in [
        Setting::Curve(config.baseline.hc1_heat_curve),
        Setting::MinFlow(MinFlow::Baseline),
        Setting::Zone(ZoneMode::Auto),
    ] {
        match setting.ensure(config) {
            Ok(result) => results.push(result),
            Err(error) => failures.push(format!("{error:#}")),
        }
    }
    ensure!(
        failures.is_empty(),
        "unverified heating handback: {}",
        failures.join("; ")
    );
    Ok(results)
}

fn reinitialize_ebus(config: &Config) -> Result<Vec<String>> {
    // Set the zone mode last, after the safe initial curve and flow floor.
    [
        Setting::Curve(config.baseline.hc1_heat_curve),
        Setting::MinFlow(MinFlow::Adaptive),
        Setting::Zone(ZoneMode::Night),
    ]
    .into_iter()
    .map(|setting| setting.ensure(config))
    .collect()
}

// ---------------------------------------------------------------------------
// Forecast management
// ---------------------------------------------------------------------------

fn get_forecast_for_hour(
    client: &Client,
    config: &Config,
    cache: &Arc<Mutex<Option<ForecastCache>>>,
    now: NaiveDateTime,
) -> Option<ForecastHour> {
    let mut guard = cache.lock().unwrap();

    // Check if cache is still valid
    let target_hour = now.format("%Y-%m-%dT%H:00").to_string();
    let needs_refresh = match &*guard {
        None => true,
        Some(fc) => {
            fc.fetched_at.elapsed() >= Duration::from_secs(config.model.forecast_cache_secs)
                || !fc.hours.iter().any(|h| h.time == target_hour)
        }
    };

    if needs_refresh {
        match fetch_forecast(client, &config.model.forecast_url) {
            Ok(hours) => {
                info!("forecast refreshed: {} hours", hours.len());
                *guard = Some(ForecastCache {
                    hours,
                    fetched_at: Instant::now(),
                });
            }
            Err(e) => {
                warn!("forecast fetch failed: {e}");
                // Fall back to live outside temperature if the cache expired.
            }
        }
    }

    guard
        .as_ref()
        .filter(|fc| {
            fc.fetched_at.elapsed() < Duration::from_secs(config.model.forecast_cache_secs)
        })
        .and_then(|fc| fc.hours.iter().find(|h| h.time == target_hour).cloned())
}

// ---------------------------------------------------------------------------
// V2 model-predictive control
// ---------------------------------------------------------------------------

struct ModelCalculation {
    forecast_outside_c: Option<f64>,
    forecast_solar_w_m2: Option<f64>,
    required_mwt: Option<f64>,
    required_flow: Option<f64>,
    required_curve: Option<f64>,
    suppress_inner_flow_chase: bool,
    reason: String,
}

/// Core V2 calculation: forecast conditions → required flow temp and initial curve.
///
/// End-to-end: target_leather → required MWT (live solver) → required flow (MWT + ΔT/2)
///             → required curve (heat curve formula, initial guess only)
fn calculate_required_curve_for_target(
    config: &Config,
    target_leather_c: f64,
    outside_temp: f64,
    live_delta_t: Option<f64>,
    forecast: Option<&ForecastHour>,
) -> ModelCalculation {
    let model = &config.model;

    // Use forecast if available, else fall back to live outside temp
    let (effective_outside, effective_solar, source) = match forecast {
        Some(fh) => (
            fh.temperature_c,
            horizontal_to_sw_vertical(fh.direct_radiation_w_m2),
            "forecast",
        ),
        None => (outside_temp, 0.0, "live"),
    };

    // Step 1: Solve for required MWT using thermal physics model
    let required_mwt = match heatpump_analysis::thermal::bisect_mwt_for_room(
        "leather",
        target_leather_c,
        effective_outside,
        effective_solar, // irr_sw
        0.0,             // irr_ne (not available from forecast)
    ) {
        Ok(mwt) => mwt,
        Err(e) => {
            warn!("thermal solver failed: {}, falling back to no-MWT", e);
            None
        }
    };

    // Step 2: MWT → flow temp
    let delta_t = live_delta_t.unwrap_or(model.default_delta_t_c);
    let required_flow = required_mwt
        .map(|mwt| mwt + delta_t / 2.0)
        .filter(|flow| flow.is_finite())
        .map(|flow| flow.clamp(19.0, 45.0));

    // Step 3: flow → curve (initial guess via formula; inner loop will converge)
    let mut warm_end_curve_fallback = false;
    let required_curve = required_flow.map(|flow| {
        let outside_gap_c = model.setpoint_c - effective_outside;
        let warm_low_load = outside_gap_c <= WARM_END_FORMULA_DISABLE_MARGIN_C
            && flow <= WARM_END_LOW_LOAD_MAX_FLOW_C;
        let curve = if warm_low_load {
            warm_end_curve_fallback = true;
            config.baseline.hc1_heat_curve
        } else {
            curve_for_flow(
                flow,
                model.setpoint_c,
                effective_outside,
                model.heat_curve_exponent,
            )
        };
        round2(clamp_curve(curve))
    });

    let reason = format!(
        "target={:.1}°C {} outside={:.1}°C solar={:.0}W/m² → MWT={} flow={} curve={}{}",
        target_leather_c,
        source,
        effective_outside,
        effective_solar,
        required_mwt
            .map(|v| format!("{:.1}", v))
            .unwrap_or("N/A".into()),
        required_flow
            .map(|v| format!("{:.1}", v))
            .unwrap_or("N/A".into()),
        required_curve
            .map(|v| format!("{:.2}", v))
            .unwrap_or("N/A".into()),
        if warm_end_curve_fallback {
            format!(
                " (warm-end fallback: outside {:.1}°C within {:.1}°C of setpoint {:.1}°C and low-load flow, using baseline seed without inner flow chase)",
                effective_outside, WARM_END_FORMULA_DISABLE_MARGIN_C, model.setpoint_c
            )
        } else {
            String::new()
        },
    );

    ModelCalculation {
        forecast_outside_c: Some(effective_outside),
        forecast_solar_w_m2: Some(effective_solar),
        required_mwt,
        required_flow,
        required_curve,
        suppress_inner_flow_chase: warm_end_curve_fallback,
        reason,
    }
}

/// Overnight target is the bottom of the comfort band.
/// Coast is free; once leather reaches this floor the thermal solver
/// holds it there at minimum flow → minimum electrical input.
const OVERNIGHT_COMFORT_FLOOR_OFFSET_C: f64 = 0.5;
/// Deadband for coast→heat transition.  Sensor resolution is 0.1°C;
/// 0.15°C avoids hunting on sensor noise without wasting coast time.
const OVERNIGHT_COAST_MARGIN_C: f64 = 0.15;
const DHW_NORMAL_ELEC_KWH: f64 = 2.4;
const DHW_ECO_ELEC_KWH: f64 = 1.9;

#[derive(Debug, Clone)]
struct BatteryHeadroom {
    #[cfg(test)]
    discretionary_headroom_kwh: f64,
    #[cfg(test)]
    dhw_event_kwh: f64,
    adequate_to_next_cosy: bool,
}

fn overnight_target_leather(model: &ModelConfig, now: NaiveTime) -> f64 {
    let waking_start = parse_time(&model.waking_start)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(7, 0, 0).unwrap());
    let waking_end =
        parse_time(&model.waking_end).unwrap_or_else(|| NaiveTime::from_hms_opt(23, 0, 0).unwrap());

    if now >= waking_start && now < waking_end {
        return model.target_leather_c;
    }

    // Flat overnight target = bottom of comfort band.
    // Coast mechanism handles T > this (free).  Thermal solver
    // handles T <= this (minimum flow = minimum electrical input).
    (model.target_leather_c - OVERNIGHT_COMFORT_FLOOR_OFFSET_C).max(model.setpoint_c)
}

fn should_coast_overnight(
    model: &ModelConfig,
    now: NaiveTime,
    current_leather_c: f64,
    outside_c: f64,
    target_leather_c: f64,
) -> bool {
    if is_waking_hours(model, now) {
        return false;
    }
    if outside_c < 2.0 {
        return false;
    }
    if hours_until_time(
        now,
        parse_time(&model.waking_start)
            .unwrap_or_else(|| NaiveTime::from_hms_opt(7, 0, 0).unwrap()),
    ) <= 0.5
    {
        return false;
    }
    current_leather_c >= target_leather_c + OVERNIGHT_COAST_MARGIN_C
}

fn estimate_dhw_event_kwh(hwc_mode: Option<&str>) -> f64 {
    if hwc_mode
        .map(|mode| mode.to_lowercase().contains("eco"))
        .unwrap_or(false)
    {
        DHW_ECO_ELEC_KWH
    } else {
        DHW_NORMAL_ELEC_KWH
    }
}

fn assess_battery_headroom(
    discretionary_headroom_kwh: Option<f64>,
    hwc_mode: Option<&str>,
) -> Option<BatteryHeadroom> {
    let discretionary_headroom_kwh = discretionary_headroom_kwh?;
    let dhw_event_kwh = estimate_dhw_event_kwh(hwc_mode);
    let adequate_to_next_cosy = discretionary_headroom_kwh >= dhw_event_kwh;

    Some(BatteryHeadroom {
        #[cfg(test)]
        discretionary_headroom_kwh,
        #[cfg(test)]
        dhw_event_kwh,
        adequate_to_next_cosy,
    })
}

// ---------------------------------------------------------------------------
// Outer loop: model-predictive control (every control_every_seconds = 900s)
// ---------------------------------------------------------------------------

struct HeatingSample {
    status: Option<String>,
    outside: Option<f64>,
    flow_desired: Option<f64>,
    flow_actual: Option<f64>,
    return_actual: Option<f64>,
    curve: Option<f64>,
    started: Instant,
}

impl HeatingSample {
    fn read(config: &Config) -> Self {
        let started = Instant::now();
        let outside = outside_temperature(config);
        let flow_desired = parse_f64(ebusd_read(config, "700", "Hc1ActualFlowTempDesired"))
            .filter(|v| (0.0..=80.0).contains(v));
        let flow_actual = parse_f64(ebusd_read(config, "hmu", "RunDataFlowTemp"))
            .filter(|v| (0.0..=80.0).contains(v));
        let return_actual = parse_f64(ebusd_read(config, "hmu", "RunDataReturnTemp"))
            .filter(|v| (0.0..=80.0).contains(v));
        let curve =
            parse_f64(ebusd_read(config, "700", "Hc1HeatCurve")).filter(|v| valid_curve(*v));
        // Read this last so a change into DHW/defrost is less likely to race a write.
        let status = control_status(config).ok();
        Self {
            status,
            outside,
            flow_desired,
            flow_actual,
            return_actual,
            curve,
            started,
        }
    }
}

fn outer_heating(
    config: &Config,
    state: &mut RuntimeState,
    sample: &HeatingSample,
    leather: Option<RoomSample>,
    forecast: Option<&ForecastHour>,
    now: DateTime<Local>,
    entry: &mut DecisionLog,
) -> Result<()> {
    let acquired_at = Instant::now();
    state.clear_target();
    let status = sample.status.as_deref();
    ensure!(
        sample.started.elapsed() < SAMPLE_MAX_AGE,
        "stale eBUS sample"
    );
    if status.is_some_and(|s| {
        s.to_ascii_lowercase().contains("warm_water") || s.to_ascii_lowercase().contains("defrost")
    }) {
        entry.action = "hold_busy".into();
        entry.reason = "DHW or defrost; heating control held".into();
        return Ok(());
    }
    let outside = sample
        .outside
        .context("missing or invalid outdoor temperature")?;
    let current_curve = sample.curve.context("missing or invalid heating curve")?;
    let flow_desired = sample
        .flow_desired
        .filter(|v| (0.0..=45.0).contains(v))
        .context("missing or invalid VRC 700 flow demand")?;
    let leather = leather.context("missing Leather sample")?;
    let room_ttl = leather
        .remaining(Utc::now())
        .context("invalid or stale Leather sample")?;
    ensure!(
        heating_status(status),
        "missing or unrecognized heat pump status {status:?}"
    );
    ensure!(outside <= 17.0, "above the 17°C adaptive heating limit");
    let sample_deadline = (acquired_at + room_ttl).min(sample.started + SAMPLE_MAX_AGE);

    let live_dt = match (status, sample.flow_actual, sample.return_actual) {
        (Some("Heating_Compressor_active"), Some(f), Some(r))
            if (1.0..=12.0).contains(&(f - r)) =>
        {
            Some(f - r)
        }
        _ => None, // optional refinement; model uses its configured ΔT otherwise
    };
    let now_time = now.time();
    let waking = is_waking_hours(&config.model, now_time);
    let mut target = None;
    let mut model = None;
    let (action, reason, curve) = match state.mode {
        Mode::Occupied => {
            let target_leather = if waking {
                config.model.target_leather_c
            } else {
                overnight_target_leather(&config.model, now_time)
            };
            if should_coast_overnight(
                &config.model,
                now_time,
                leather.temperature,
                outside,
                target_leather,
            ) {
                if !state.heating_off {
                    entry.write_results.push(
                        Setting::Zone(ZoneMode::Off)
                            .ensure_before(config, Some(sample_deadline))?,
                    );
                    state.heating_off = true;
                }
                entry.action = "overnight_coast".into();
                entry.reason = format!(
                    "trajectory target {target_leather:.1}°C, Leather {:.1}°C, outside {outside:.1}°C",
                    leather.temperature
                );
                return Ok(());
            }

            let calc = calculate_required_curve_for_target(
                config,
                target_leather,
                outside,
                live_dt,
                forecast,
            );
            let flow = calc
                .required_flow
                .context("model supplied no safe target flow")?;
            let curve = calc
                .required_curve
                .filter(|v| valid_curve(*v))
                .context("model supplied no safe curve")?;
            if !calc.suppress_inner_flow_chase {
                target = Some(flow);
            }
            let adjust = (curve - current_curve).abs() > config.model.curve_deadband
                && !should_defer_outer_curve_reset(
                    current_curve,
                    curve,
                    flow,
                    Some(flow_desired),
                    config.model.inner_loop_deadband_c,
                );
            let reason = calc.reason.clone();
            model = Some(calc);
            let action = if !adjust {
                "hold"
            } else if waking {
                "daytime_model"
            } else {
                "overnight_model"
            };
            (action, reason, adjust.then_some(curve))
        }
        Mode::ShortAbsence => (
            "short_absence_setback",
            "short absence cost bias".into(),
            Some(round2((current_curve - 0.10).max(CURVE_FLOOR))),
        ),
        Mode::AwayUntil => {
            let hours = (state.away_until.context("missing away return")? - Utc::now())
                .num_seconds() as f64
                / 3600.0;
            ensure!(hours > 0.0, "away return elapsed");
            let (curve, reason) = if hours > 20.0 {
                (0.30, "deep away setback".into())
            } else if hours > 6.0 {
                (0.45, "away warm-up stage 1".into())
            } else {
                let calc = calculate_required_curve_for_target(
                    config,
                    config.model.target_leather_c,
                    outside,
                    live_dt,
                    forecast,
                );
                let flow = calc
                    .required_flow
                    .context("model supplied no safe away target flow")?;
                if !calc.suppress_inner_flow_chase {
                    target = Some(flow);
                }
                let curve = calc
                    .required_curve
                    .context("model supplied no safe away curve")?;
                let reason = calc.reason.clone();
                model = Some(calc);
                (curve, reason)
            };
            (
                "away_control",
                format!("{reason} ({hours:.1}h to return)"),
                Some(curve),
            )
        }
        _ => unreachable!("passive outer heating call"),
    };

    let deadline = acquired_at + room_ttl.min(Duration::from_secs(config.control_every_seconds));
    ensure!(
        Instant::now() < deadline && sample.started.elapsed() < SAMPLE_MAX_AGE,
        "outer inputs expired before write"
    );
    if state.heating_off {
        entry
            .write_results
            .push(Setting::Zone(ZoneMode::Night).ensure_before(config, Some(sample_deadline))?);
        state.heating_off = false;
    }
    if let Some(curve) = curve {
        ensure!(
            Instant::now() < deadline && sample.started.elapsed() < SAMPLE_MAX_AGE,
            "outer inputs expired before curve write"
        );
        entry
            .write_results
            .push(Setting::Curve(curve).ensure_before(config, Some(sample_deadline))?);
        entry.curve_after = Some(curve);
        if curve > CURVE_WARN_THRESHOLD {
            warn!("outer: curve {curve:.2} exceeds warning threshold {CURVE_WARN_THRESHOLD:.2}");
        }
    }
    if let Some(calc) = model {
        entry.forecast_outside_c = calc.forecast_outside_c;
        entry.forecast_solar_w_m2 = calc.forecast_solar_w_m2;
        entry.model_required_mwt = calc.required_mwt;
        entry.model_required_flow = calc.required_flow;
        entry.model_required_curve = calc.required_curve;
    }
    state.target_flow_c = target;
    state.target_deadline = target.map(|_| deadline);
    state.last_calc_outside_c = entry.forecast_outside_c;
    entry.target_flow_c = state.inner_target(Instant::now());
    entry.action = action.into();
    entry.reason = reason;
    Ok(())
}

fn run_outer_cycle(
    service: &ServiceState,
    client: &Client,
    forecast_cache: &Arc<Mutex<Option<ForecastCache>>>,
) -> Result<()> {
    let config = &service.config;
    let mut entry = {
        let mut state = service.runtime.lock().unwrap();
        if service.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        if !state.mode.is_active() && state.recovery_required() {
            let mode = state.mode;
            handback(config, &mut state, mode, "retrying unverified handback")?;
        }
        let forecast = if state.mode.is_active() {
            get_forecast_for_hour(client, config, forecast_cache, Local::now().naive_local())
        } else {
            None
        };
        let leather = control_room_sample(config);
        let sample = HeatingSample::read(config);
        let now = Local::now();
        let forecast =
            forecast.filter(|hour| hour.time == now.format("%Y-%m-%dT%H:00").to_string());
        let mut entry = DecisionLog {
            ts: Utc::now(),
            mode: state.mode,
            tariff_period: classify_tariff_period(config, now.time()),
            leather_temp_c: leather.as_ref().ok().map(|r| r.temperature),
            aldora_temp_c: None,
            outside_temp_c: sample.outside,
            hwc_storage_temp_c: None,
            dhw_t1_c: None,
            hwc_mode: None,
            battery_soc_pct: None,
            battery_power_w: None,
            battery_home_w: None,
            battery_headroom_to_next_cosy_kwh: None,
            battery_adequate_to_next_cosy: None,
            run_status: sample.status.clone(),
            compressor_util: None,
            elec_consumption_w: None,
            yield_power_kw: None,
            flow_desired_c: sample.flow_desired,
            flow_actual_c: sample.flow_actual,
            return_actual_c: sample.return_actual,
            curve_before: sample.curve,
            curve_after: sample.curve,
            target_flow_c: None,
            forecast_outside_c: None,
            forecast_solar_w_m2: None,
            model_required_mwt: None,
            model_required_flow: None,
            model_required_curve: None,
            action: "hold".into(),
            reason: "passive mode".into(),
            write_results: vec![],
        };
        if state.mode.is_active() && !service.stopping.load(Ordering::Acquire) {
            // Startup/activation verified our ownership. Re-check the mode before
            // a periodic decision so manual intervention doesn't get ignored.
            let zone = if state.heating_off {
                ZoneMode::Off
            } else {
                ZoneMode::Night
            };
            let result = Setting::Zone(zone).verify(config).and_then(|()| {
                outer_heating(
                    config,
                    &mut state,
                    &sample,
                    leather.as_ref().ok().copied(),
                    forecast.as_ref(),
                    now,
                    &mut entry,
                )
            });
            if let Err(error) = result {
                let reason = format!("outer control suspended: {error:#}");
                error!("{reason}; Leather query: {:?}", leather.as_ref().err());
                // Bad telemetry is not authority to write a baseline or change
                // period. Hold until a new verified cycle or manual hand-back.
                state.clear_target();
                state.last_reason = reason.clone();
                entry.action = "hold_unverified".into();
                entry.reason = reason;
                entry.target_flow_c = None;
            }
        }
        entry
    };

    // Observational reads/logging don't hold the writer lock and cannot drive
    // an actuator. In particular DHW and Aldora are observation only.
    entry.aldora_temp_c = query_latest_room_temp(client, config, &config.topics.aldora_temp)
        .ok()
        .flatten();
    entry.hwc_storage_temp_c = parse_f64(ebusd_read(config, "700", "HwcStorageTemp"));
    entry.hwc_mode = ebusd_read(config, "hmu", "HwcMode").ok();
    entry.dhw_t1_c = query_latest_dhw_t1(client, config).ok().flatten();
    let tesla = |topic| {
        query_latest_topic_value(client, config, topic, "value", "-30m")
            .ok()
            .flatten()
            .filter(|v| v.is_finite())
    };
    entry.battery_soc_pct = tesla(&config.topics.tesla_soc_pct);
    entry.battery_power_w = tesla(&config.topics.tesla_battery_w);
    entry.battery_home_w = tesla(&config.topics.tesla_home_w);
    entry.battery_headroom_to_next_cosy_kwh = tesla(&config.topics.tesla_headroom_to_next_cosy_kwh);
    entry.battery_adequate_to_next_cosy = assess_battery_headroom(
        entry.battery_headroom_to_next_cosy_kwh,
        entry.hwc_mode.as_deref(),
    )
    .map(|b| b.adequate_to_next_cosy);
    entry.compressor_util = parse_f64(ebusd_read(config, "hmu", "CurrentCompressorUtil"));
    entry.elec_consumption_w =
        parse_f64(ebusd_read(config, "hmu", "RunDataElectricPowerConsumption"));
    entry.yield_power_kw = parse_f64(ebusd_read(config, "hmu", "CurrentYieldPower"));
    write_jsonl(&config.jsonl_log_file, &entry)?;
    if let Err(err) = write_decision_log(client, config, &entry) {
        warn!("failed to write TSDB decision log: {err}");
    }
    info!("outer: {}", serde_json::to_string(&entry)?);
    Ok(())
}

fn run_inner_cycle(service: &ServiceState) -> Result<()> {
    let config = &service.config;
    let mut state = service.runtime.lock().unwrap();
    if service.stopping.load(Ordering::Acquire) {
        return Ok(());
    }
    let Some(target_flow) = state.inner_target(Instant::now()) else {
        state.clear_target();
        return Ok(());
    };
    let started = Instant::now();
    let flow = parse_f64(ebusd_read(config, "700", "Hc1ActualFlowTempDesired"));
    let curve = parse_f64(ebusd_read(config, "700", "Hc1HeatCurve")).filter(|v| valid_curve(*v));
    let outside = outside_temperature(config);
    let zone = Setting::Zone(ZoneMode::Night).verify(config);
    let status = control_status(config).ok();
    if zone.is_err()
        || !heating_status(status.as_deref())
        || !outside.is_some_and(|v| v <= 17.0)
        || started.elapsed() >= SAMPLE_MAX_AGE
        || state.inner_target(Instant::now()).is_none()
        || state.away_until.is_some_and(|t| t <= Utc::now())
        || service.stopping.load(Ordering::Acquire)
    {
        state.clear_target();
        return Ok(());
    }
    let (Some(fd), Some(cb)) = (flow.filter(|v| (0.0..=45.0).contains(v)), curve) else {
        state.clear_target();
        return Ok(());
    };
    // Standby/low load means no active demand; don't chase 0°C.
    if fd < 1.0 {
        return Ok(());
    }
    let error = target_flow - fd;
    let model = &config.model;
    let (gain, deadband) = if cb < 0.25 {
        (
            model.inner_loop_gain * 0.5,
            model.inner_loop_deadband_c * 2.0,
        )
    } else {
        (model.inner_loop_gain, model.inner_loop_deadband_c)
    };
    if error.abs() <= deadband {
        return Ok(());
    }
    let adjustment = (gain * error).clamp(-model.inner_loop_max_step, model.inner_loop_max_step);
    let new_curve = round2(clamp_curve(cb + adjustment));
    if (new_curve - cb).abs() < 0.005 {
        return Ok(());
    }
    let deadline = state.target_deadline.unwrap().min(started + SAMPLE_MAX_AGE);
    match Setting::Curve(new_curve).ensure_before(config, Some(deadline)) {
        Ok(result) => {
            info!(target_flow, flow_desired=fd, old_curve=cb, %result, "inner adjustment")
        }
        Err(error) => {
            let reason = format!("inner control suspended: {error:#}");
            error!("{reason}");
            state.clear_target();
            state.last_reason = reason;
        }
    }
    Ok(())
}

fn control_loop(service: ServiceState) {
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("build forecast client");
    let forecast = Arc::new(Mutex::new(None));
    let mut last_outer = None;
    let mut last_activation = None;
    while !service.stopping.load(Ordering::Acquire) {
        if Instant::now() >= service.ready_at {
            let activation = {
                let state = service.runtime.lock().unwrap();
                state.verified_at.filter(|_| state.mode.is_active())
            };
            if activation != last_activation
                || last_outer.is_none_or(|last: Instant| {
                    last.elapsed().as_secs() >= service.config.control_every_seconds
                })
            {
                last_outer = Some(Instant::now());
                last_activation = activation;
                if let Err(err) = run_outer_cycle(&service, &client, &forecast) {
                    error!("outer cycle failed: {err:#}");
                }
            }
            if let Err(err) = run_inner_cycle(&service) {
                error!("inner cycle failed: {err:#}");
            }
        }
        std::thread::park_timeout(Duration::from_secs(service.config.sample_every_seconds));
    }
}

// ---------------------------------------------------------------------------
// HTTP API
// ---------------------------------------------------------------------------

fn build_status_snapshot(config: &Config, runtime: RuntimeState) -> StatusSnapshot {
    let target_flow_c = runtime.target_flow_c;
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("status client");

    let current_curve = parse_f64(ebusd_read(config, "700", "Hc1HeatCurve"));
    let actual_flow_desired_c = parse_f64(ebusd_read(config, "700", "Hc1ActualFlowTempDesired"));
    let actual_flow_c = parse_f64(ebusd_read(config, "hmu", "RunDataFlowTemp"));
    let return_c = parse_f64(ebusd_read(config, "hmu", "RunDataReturnTemp"));
    let outside_c = parse_f64(ebusd_read(config, "700", "DisplayedOutsideTemp"));
    let hwc_storage_c = parse_f64(ebusd_read(config, "700", "HwcStorageTemp"));
    let run_status = ebusd_read(config, "hmu", "RunDataStatuscode").ok();

    let leather_c = query_latest_room_temp(&client, config, &config.topics.leather_temp)
        .ok()
        .flatten();
    let aldora_c = query_latest_room_temp(&client, config, &config.topics.aldora_temp)
        .ok()
        .flatten();
    let t1_c = query_latest_dhw_t1(&client, config).ok().flatten();
    let battery_soc_pct = query_latest_topic_value(
        &client,
        config,
        &config.topics.tesla_soc_pct,
        "value",
        "-30m",
    )
    .ok()
    .flatten();
    let battery_power_w = query_latest_topic_value(
        &client,
        config,
        &config.topics.tesla_battery_w,
        "value",
        "-30m",
    )
    .ok()
    .flatten();
    let battery_home_w = query_latest_topic_value(
        &client,
        config,
        &config.topics.tesla_home_w,
        "value",
        "-30m",
    )
    .ok()
    .flatten();
    let battery_headroom_to_next_cosy_kwh = query_latest_topic_value(
        &client,
        config,
        &config.topics.tesla_headroom_to_next_cosy_kwh,
        "value",
        "-30m",
    )
    .ok()
    .flatten();

    let likely_active = run_status
        .as_deref()
        .unwrap_or_default()
        .to_lowercase()
        .contains("warm_water");

    let mut warnings = Vec::new();
    if leather_c.is_none() {
        warnings.push("leather temperature unavailable".to_string());
    }
    if t1_c.is_none() {
        warnings.push("DHW T1 unavailable".to_string());
    }
    if battery_headroom_to_next_cosy_kwh.is_none() {
        warnings.push("battery headroom signal unavailable".to_string());
    }
    if current_curve.is_none() {
        warnings.push("current heat curve unavailable from eBUS".to_string());
    }

    StatusSnapshot {
        runtime,
        service: StatusService {
            state_file: config.state_file.display().to_string(),
            jsonl_log_file: config.jsonl_log_file.display().to_string(),
        },
        heating: StatusHeating {
            current_curve,
            target_flow_c,
            actual_flow_desired_c,
            actual_flow_c,
            return_c,
            outside_c,
            leather_c,
            aldora_c,
            run_status,
        },
        dhw: StatusDhw {
            t1_c,
            hwc_storage_c,
            battery_soc_pct,
            battery_power_w,
            battery_home_w,
            battery_headroom_to_next_cosy_kwh,
            target_c: config.dhw.target_c,
            trigger_c: config.dhw.charge_trigger_c,
            likely_active,
        },
        warnings,
    }
}

fn handback(
    config: &Config,
    state: &mut RuntimeState,
    mode: Mode,
    reason: &str,
) -> Result<Vec<String>> {
    debug_assert!(!mode.is_active());
    state.mode = mode;
    state.away_until = None;
    state.clear_target();
    state.verified_at = None;
    state.needs_handback = true;
    state.last_reason = format!("{reason}; handback pending");

    // Stop adaptive control in memory even if local persistence fails. Still
    // try to hand back physical control and never report a partial success.
    let marker = save_runtime_state(&config.state_file, state);
    let results = match restore_baseline(config) {
        Ok(results) => results,
        Err(error) => {
            state.last_reason = format!("{reason}; {error:#}");
            let _ = save_runtime_state(&config.state_file, state);
            return Err(error).context("heating handback remains pending");
        }
    };
    marker.context("save pending handback marker")?;
    let mut verified = state.clone();
    verified.needs_handback = false;
    verified.heating_off = false;
    verified.verified_at = Some(Utc::now());
    verified.last_reason = reason.into();
    save_runtime_state(&config.state_file, &verified).context("persist verified handback")?;
    *state = verified;
    Ok(results)
}

fn recover_if_needed(
    config: &Config,
    state: &mut RuntimeState,
    reason: &str,
) -> Result<Vec<String>> {
    if state.recovery_required() {
        handback(config, state, Mode::Disabled, reason)
    } else {
        Ok(Vec::new())
    }
}

fn validate_baseline(config: &Config) -> Result<()> {
    ensure!(
        config.baseline.z1_op_mode == "auto",
        "heating handback baseline.z1_op_mode must be auto"
    );
    Setting::Curve(config.baseline.hc1_heat_curve).fields()?;
    Ok(())
}

fn validate_control_config(config: &Config) -> Result<()> {
    let model = &config.model;
    ensure!(
        (1..=1800).contains(&config.control_every_seconds)
            && (1..=config.control_every_seconds).contains(&config.sample_every_seconds)
            && config.startup_grace_seconds <= 3600,
        "invalid control/sample/grace timing"
    );
    ensure!(
        (15.0..=25.0).contains(&model.target_leather_c)
            && model.setpoint_c == 19.0
            && (0.5..=3.0).contains(&model.heat_curve_exponent)
            && (1.0..=12.0).contains(&model.default_delta_t_c)
            && (0.0..=1.0).contains(&model.curve_deadband)
            && (0.0..=1.0).contains(&model.inner_loop_gain)
            && (0.0..=10.0).contains(&model.inner_loop_deadband_c)
            && (0.0..=0.2).contains(&model.inner_loop_max_step),
        "invalid adaptive model bounds"
    );
    ensure!(
        parse_time(&model.waking_start)
            .zip(parse_time(&model.waking_end))
            .is_some_and(|(start, end)| start < end),
        "invalid waking interval"
    );
    Ok(())
}

fn activate(
    config: &Config,
    state: &mut RuntimeState,
    mode: Mode,
    away_until: Option<DateTime<Utc>>,
    reason: &str,
) -> Result<Vec<String>> {
    let was_active = state.mode.is_active();
    // Durably record physical ownership before the first actuator write.
    if !was_active {
        let mut pending = state.clone();
        pending.needs_handback = true;
        pending.verified_at = None;
        pending.clear_target();
        save_runtime_state(&config.state_file, &pending).context("arm heating recovery")?;
        *state = pending;
    }

    let mut finish = || -> Result<Vec<String>> {
        let results = if !was_active {
            reinitialize_ebus(config)?
        } else {
            let mut verified = Vec::new();
            Setting::MinFlow(MinFlow::Adaptive).verify(config)?;
            let curve = parse_f64(ebusd_read(config, "700", "Hc1HeatCurve"))
                .filter(|v| valid_curve(*v))
                .context("missing or invalid heating curve")?;
            verified.push(format!("Hc1HeatCurve={curve:.2} (verified)"));
            verified.push(Setting::Zone(ZoneMode::Night).ensure(config)?);
            verified
        };
        ensure!(
            away_until.is_none_or(|t| t > Utc::now()),
            "away return elapsed during activation"
        );
        let mut verified = state.clone();
        verified.mode = mode;
        verified.away_until = away_until;
        verified.heating_off = false;
        verified.clear_target();
        verified.verified_at = Some(Utc::now());
        verified.last_reason = reason.into();
        save_runtime_state(&config.state_file, &verified).context("persist verified activation")?;
        *state = verified;
        Ok(results)
    };
    match finish() {
        Ok(results) => Ok(results),
        Err(error) => match handback(config, state, Mode::Disabled, "activation failed") {
            Ok(_) => Err(error).context("activation failed; heating returned to Vaillant"),
            Err(recovery) => Err(error).context(format!("activation failed; {recovery:#}")),
        },
    }
}

fn set_mode(
    service: &ServiceState,
    state: &mut RuntimeState,
    mode: Mode,
    away_until: Option<DateTime<Utc>>,
    reason: &str,
) -> Result<Vec<String>> {
    ensure!(
        !service.stopping.load(Ordering::Acquire),
        "controller is stopping"
    );
    let config = &service.config;
    if !mode.is_active() {
        return handback(config, state, mode, reason);
    }
    ensure!(
        Instant::now() >= service.ready_at,
        "startup grace still in effect"
    );
    ensure!(
        state.mode.is_active() || !state.recovery_required(),
        "complete heating handback before activation"
    );
    ensure!(
        away_until.is_none_or(|t| t > Utc::now()),
        "away return elapsed while queued"
    );
    let room =
        control_room_sample(config).context("activation requires fresh Leather temperature")?;
    let outside =
        outside_temperature(config).context("activation requires valid outdoor temperature")?;
    ensure!(outside <= 17.0, "outdoors above adaptive heating limit");
    let max_flow = parse_f64(ebusd_read(config, "700", "Hc1MaxFlowTempDesired"));
    ensure!(
        max_flow.is_some_and(|v| (19.0..=45.0).contains(&v)),
        "activation requires a verified VRC 700 max heating flow of at most 45°C"
    );
    let night_setpoint = parse_f64(ebusd_read(config, "700", "Z1NightTemp"));
    ensure!(
        night_setpoint == Some(config.model.setpoint_c),
        "activation requires VRC 700 Z1NightTemp={}°C",
        config.model.setpoint_c
    );
    let status = control_status(config)?;
    ensure!(
        heating_status(Some(&status)),
        "heat pump is busy or status is unknown: {status:?}"
    );
    ensure!(
        room.remaining(Utc::now()).is_some(),
        "Leather sample expired before activation"
    );
    ensure!(
        !service.stopping.load(Ordering::Acquire),
        "controller is stopping"
    );
    activate(config, state, mode, away_until, reason)
}

async fn api_status(State(service): State<ServiceState>) -> impl IntoResponse {
    match tokio::task::spawn_blocking(move || {
        StatusResponse::from(&*service.runtime.lock().unwrap())
    })
    .await
    {
        Ok(status) => Json(status).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn change_mode(
    service: ServiceState,
    mode: Mode,
    away_until: Option<DateTime<Utc>>,
    reason: &'static str,
) -> impl IntoResponse {
    if mode == Mode::AwayUntil && !away_until.is_some_and(|time| time > Utc::now()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false, "error": "return_at must be in the future",
            })),
        );
    }
    tokio::task::spawn_blocking(move || {
        let mut state = service.runtime.lock().unwrap();
        let result = set_mode(&service, &mut state, mode, away_until, reason);
        let mut response = serde_json::json!(StatusResponse::from(&*state));
        match result {
            Ok(registers) => {
                response["ok"] = true.into();
                response["verified"] = serde_json::json!(registers);
                response["action"] = if mode.is_active() {
                    "activated"
                } else {
                    "handed_back"
                }
                .into();
                if !mode.is_active() {
                    response["restored"] = response["verified"].clone();
                }
                if let Some(return_at) = away_until {
                    response["return_at"] = serde_json::json!(return_at);
                }
                (StatusCode::OK, Json(response))
            }
            Err(error) => {
                error!("{error:#}");
                response["ok"] = false.into();
                response["error"] = format!("{error:#}").into();
                (StatusCode::SERVICE_UNAVAILABLE, Json(response))
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": "mode transition failed"})),
        )
    })
}

async fn api_mode_occupied(State(state): State<ServiceState>) -> impl IntoResponse {
    change_mode(state, Mode::Occupied, None, "HTTP occupied").await
}

async fn api_mode_short_absence(State(state): State<ServiceState>) -> impl IntoResponse {
    change_mode(state, Mode::ShortAbsence, None, "HTTP short_absence").await
}

async fn api_mode_disabled(State(state): State<ServiceState>) -> impl IntoResponse {
    change_mode(state, Mode::Disabled, None, "HTTP disabled").await
}

async fn api_mode_monitor_only(State(state): State<ServiceState>) -> impl IntoResponse {
    change_mode(state, Mode::MonitorOnly, None, "HTTP monitor_only").await
}

async fn api_mode_away(
    State(state): State<ServiceState>,
    Json(body): Json<AwayRequest>,
) -> impl IntoResponse {
    change_mode(
        state,
        Mode::AwayUntil,
        Some(body.return_at),
        "HTTP away_until",
    )
    .await
}

async fn api_kill(State(state): State<ServiceState>) -> impl IntoResponse {
    change_mode(state, Mode::Disabled, None, "HTTP kill / heating handback").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Mutex, OnceLock};
    use std::thread;

    fn serve_json_once(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test HTTP server");
        let addr = listener.local_addr().expect("test server addr");
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test client");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write test response");
        });
        format!("http://{}", addr)
    }

    fn forecast_time(hour: u32) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(&format!("2026-04-05T{hour:02}:00"), "%Y-%m-%dT%H:%M")
            .unwrap()
    }

    fn sample_forecast_hour(hour: u32, temperature_c: f64) -> ForecastHour {
        ForecastHour {
            time: forecast_time(hour).format("%Y-%m-%dT%H:%M").to_string(),
            temperature_c,
            humidity_pct: 80.0,
            direct_radiation_w_m2: 0.0,
        }
    }

    fn test_config() -> Config {
        default_config()
    }

    fn temp_state_file(name: &str) -> PathBuf {
        let unique = format!(
            "adaptive-heating-mvp-test-{}-{}-{}.toml",
            name,
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        std::env::temp_dir().join(unique)
    }

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn test_service_state(mode: Mode) -> ServiceState {
        let mut config = test_config();
        config.state_file = temp_state_file(match mode {
            Mode::Occupied => "occupied",
            Mode::ShortAbsence => "short_absence",
            Mode::AwayUntil => "away_until",
            Mode::Disabled => "disabled",
            Mode::MonitorOnly => "monitor_only",
        });
        config.ebusd_port = 9;

        let runtime = RuntimeState {
            mode,
            needs_handback: mode.is_active(),
            ..RuntimeState::default()
        };

        ServiceState {
            config,
            runtime: Arc::new(Mutex::new(runtime)),
            stopping: Arc::new(AtomicBool::new(false)),
            ready_at: Instant::now(),
        }
    }

    fn ebus_script(script: Vec<(&'static str, &'static str)>) -> (u16, thread::JoinHandle<()>) {
        ebus_script_with_hook(script, |_| {})
    }

    fn ebus_script_with_hook(
        script: Vec<(&'static str, &'static str)>,
        mut before_reply: impl FnMut(&str) + Send + 'static,
    ) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            for (expected, reply) in script {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(e) => panic!("expected {expected:?}: {e}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut command = String::new();
                stream.read_to_string(&mut command).unwrap();
                assert_eq!(command, format!("{expected}\n"));
                before_reply(expected);
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        (port, worker)
    }

    const BASELINE_READS: [(&str, &str); 3] = [
        ("read -f -c 700 Hc1HeatCurve", "0.55000001\n\n"),
        ("read -f -c 700 Hc1MinFlowTempDesired", "20.0\n\n"),
        ("read -f -c 700 Z1OpMode", "auto\n\n"),
    ];

    fn script_service(
        mode: Mode,
        script: Vec<(&'static str, &'static str)>,
    ) -> (ServiceState, thread::JoinHandle<()>) {
        let (port, worker) = ebus_script(script);
        let mut service = test_service_state(mode);
        service.config.ebusd_port = port;
        (service, worker)
    }

    #[test]
    fn handback_is_heating_only_and_idempotent_even_after_kill() {
        let mut script = vec![
            ("read -f -c 700 Hc1HeatCurve", "0.73"),
            ("write -c 700 Hc1HeatCurve 0.55", "done"),
            BASELINE_READS[0],
            ("read -f -c 700 Hc1MinFlowTempDesired", "19"),
            ("write -c 700 Hc1MinFlowTempDesired 20", "done\n"),
            BASELINE_READS[1],
            ("read -f -c 700 Z1OpMode", "off"),
            ("write -c 700 Z1OpMode auto", "done\n"),
            BASELINE_READS[2],
        ];
        script.extend(BASELINE_READS); // repeated disable must read, not write
        let (service, peer) = script_service(Mode::Occupied, script);
        let mut state = service.runtime.lock().unwrap();
        state.heating_off = true;
        state.target_flow_c = Some(32.0);
        state.target_deadline = Some(Instant::now() + Duration::from_secs(60));
        for reason in ["kill", "repeat kill"] {
            let result = set_mode(&service, &mut state, Mode::Disabled, None, reason).unwrap();
            assert_eq!(result.len(), 3);
            assert!(!state.recovery_required());
            assert!(state.verified_at.is_some());
            assert!(state.target_flow_c.is_none());
            assert_eq!(
                load_runtime_state(&service.config.state_file).unwrap().mode,
                Mode::Disabled
            );
        }
        peer.join().unwrap();
        fs::remove_file(&service.config.state_file).unwrap();
    }

    #[test]
    fn handback_rejects_err_empty_and_wrong_readback_and_keeps_recovery_armed() {
        for (ack, readback) in [("ERR: failed", None), ("", None), ("done", Some("night"))] {
            let mut script = BASELINE_READS[..2].to_vec();
            script.extend([
                ("read -f -c 700 Z1OpMode", "night"),
                ("write -c 700 Z1OpMode auto", ack),
            ]);
            if let Some(actual) = readback {
                script.push(("read -f -c 700 Z1OpMode", actual));
            }
            script.extend(BASELINE_READS);
            let (service, peer) = script_service(Mode::Occupied, script);
            let mut state = service.runtime.lock().unwrap();
            assert!(handback(&service.config, &mut state, Mode::Disabled, "test").is_err());
            let mut saved = load_runtime_state(&service.config.state_file).unwrap();
            assert_eq!(saved.mode, Mode::Disabled);
            assert!(saved.recovery_required());
            assert!(saved.verified_at.is_none());
            assert_eq!(
                recover_if_needed(&service.config, &mut saved, "post-exit retry")
                    .unwrap()
                    .len(),
                3
            );
            assert!(!saved.recovery_required());
            peer.join().unwrap();
            fs::remove_file(&service.config.state_file).unwrap();
        }
    }

    #[test]
    fn verified_activation_arms_recovery_and_clears_previous_target() {
        let (service, peer) = script_service(
            Mode::MonitorOnly,
            vec![
                BASELINE_READS[0],
                BASELINE_READS[1],
                ("write -c 700 Hc1MinFlowTempDesired 19", "done"),
                ("read -f -c 700 Hc1MinFlowTempDesired", "19"),
                BASELINE_READS[2],
                ("write -c 700 Z1OpMode night", "done"),
                ("read -f -c 700 Z1OpMode", "night"),
            ],
        );
        let mut state = service.runtime.lock().unwrap();
        state.target_flow_c = Some(35.0);
        state.target_deadline = Some(Instant::now() + Duration::from_secs(60));
        activate(
            &service.config,
            &mut state,
            Mode::Occupied,
            None,
            "explicit",
        )
        .unwrap();
        assert_eq!(state.mode, Mode::Occupied);
        assert!(state.needs_handback);
        assert!(state.verified_at.is_some());
        let saved = load_runtime_state(&service.config.state_file).unwrap();
        assert!(saved.recovery_required() && saved.target_flow_c.is_none());
        peer.join().unwrap();
        fs::remove_file(&service.config.state_file).unwrap();
    }

    #[test]
    fn activation_failure_never_publishes_active_and_rolls_back_heating() {
        let (service, peer) = script_service(
            Mode::Disabled,
            vec![
                BASELINE_READS[0],
                BASELINE_READS[1],
                ("write -c 700 Hc1MinFlowTempDesired 19", "done"),
                ("read -f -c 700 Hc1MinFlowTempDesired", "19"),
                BASELINE_READS[2],
                ("write -c 700 Z1OpMode night", "done"),
                BASELINE_READS[2], // mismatched activation readback
                BASELINE_READS[0],
                ("read -f -c 700 Hc1MinFlowTempDesired", "19"),
                ("write -c 700 Hc1MinFlowTempDesired 20", "done"),
                BASELINE_READS[1],
                BASELINE_READS[2],
            ],
        );
        let mut state = service.runtime.lock().unwrap();
        assert!(activate(
            &service.config,
            &mut state,
            Mode::Occupied,
            None,
            "explicit"
        )
        .is_err());
        assert_eq!(state.mode, Mode::Disabled);
        assert!(!state.recovery_required());
        assert_eq!(
            load_runtime_state(&service.config.state_file).unwrap().mode,
            Mode::Disabled
        );
        peer.join().unwrap();
        fs::remove_file(&service.config.state_file).unwrap();
    }

    #[test]
    fn clean_startup_and_post_exit_do_not_touch_ebus() {
        let service = test_service_state(Mode::Disabled);
        let mut state = load_runtime_state(&service.config.state_file).unwrap();
        assert_eq!(state.mode, Mode::Disabled);
        assert!(recover_if_needed(&service.config, &mut state, "startup")
            .unwrap()
            .is_empty());
        assert!(!service.config.state_file.exists());
        state.mode = Mode::MonitorOnly;
        assert!(recover_if_needed(&service.config, &mut state, "post exit")
            .unwrap()
            .is_empty());
        assert!(!service.config.state_file.exists());
    }

    #[test]
    fn writer_lock_excludes_cli_and_service_for_same_state() {
        let config = test_service_state(Mode::Disabled).config;
        let first = lock_controller(&config).unwrap();
        assert!(lock_controller(&config).is_err());
        drop(first);
        assert!(lock_controller(&config).is_ok());
        fs::remove_file(config.state_file.with_extension("writer.lock")).unwrap();
    }

    #[test]
    fn old_or_invalid_inner_targets_are_never_used() {
        let service = test_service_state(Mode::Occupied);
        let path = &service.config.state_file;
        for (target, deadline) in [
            (34.0, None),
            (34.0, Some(Instant::now() - Duration::from_secs(1))),
            (f64::NAN, Some(Instant::now() + Duration::from_secs(60))),
            (50.0, Some(Instant::now() + Duration::from_secs(60))),
        ] {
            let mut state = service.runtime.lock().unwrap();
            state.target_flow_c = Some(target);
            state.target_deadline = deadline;
            drop(state);
            run_inner_cycle(&service).unwrap();
            assert!(service.runtime.lock().unwrap().target_flow_c.is_none());
        }
        fs::write(
            path,
            "mode = 'occupied'\nlast_reason = 'old'\ntarget_flow_c = 34.0\n",
        )
        .unwrap();
        let state = load_runtime_state(path).unwrap();
        assert_eq!(state.mode, Mode::Occupied); // old active file requires recovery
        assert!(state.recovery_required());
        assert!(state.inner_target(Instant::now()).is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_control_inputs_fail_closed() {
        let now = Utc::now();
        for (temperature, time) in [
            (f64::NAN, now),
            (70.0, now),
            (0.0, now),
            (20.0, now - chrono::TimeDelta::minutes(30)),
            (20.0, now + chrono::TimeDelta::seconds(1)),
        ] {
            assert!(RoomSample { temperature, time }.remaining(now).is_none());
        }
        assert!(RoomSample {
            temperature: 20.0,
            time: now
        }
        .remaining(now)
        .is_some());
        for status in [
            None,
            Some("Warm_Water_Compressor_active"),
            Some("Defrost"),
            Some("ERR: timeout"),
            Some("Heating_Unknown"),
            Some("-"),
        ] {
            assert!(!heating_status(status));
        }
        assert!(heating_status(Some("Heating_Compressor_active")));
        assert!(plausible_outdoors(0.0) && plausible_outdoors(-0.5));
        assert!(!plausible_outdoors(2.15352e-41) && !plausible_outdoors(-5e-39));
        assert!(parse_f64(Ok("NaN".into())).is_none());
        let mut config = test_config();
        assert!(validate_control_config(&config).is_ok());
        config.model.inner_loop_max_step = -1.0;
        assert!(validate_control_config(&config).is_err());
    }

    #[test]
    fn dhw_pump_precedes_compressor_and_blocks_heating() {
        let (service, peer) = script_service(
            Mode::Occupied,
            vec![
                (
                    "read -f -c hmu RunDataStatuscode",
                    "Heating_Compressor_active",
                ),
                ("read -f -c hmu Status01", "31;28;-;-;-;hwc"),
                (
                    "read -f -c hmu RunDataStatuscode",
                    "Heating_Compressor_active",
                ),
                ("read -f -c hmu Status01", "ERR: read timeout"),
            ],
        );
        let status = control_status(&service.config).unwrap();
        assert!(!heating_status(Some(&status)) && status.contains("Warm_Water"));
        assert!(control_status(&service.config).is_err());
        peer.join().unwrap();
    }

    #[test]
    fn outer_coast_and_recovery_use_only_verified_zone_writes() {
        let (service, peer) = script_service(
            Mode::Occupied,
            vec![
                ("read -f -c 700 Z1OpMode", "night"),
                ("write -c 700 Z1OpMode off", "done"),
                ("read -f -c 700 Z1OpMode", "off"),
                ("read -f -c 700 Z1OpMode", "off"),
                ("write -c 700 Z1OpMode night", "done"),
                ("read -f -c 700 Z1OpMode", "night"),
            ],
        );
        let mut sample = HeatingSample {
            status: Some("Heating_Compressor_active".into()),
            outside: Some(5.0),
            flow_desired: Some(32.0),
            flow_actual: Some(31.0),
            return_actual: Some(28.0),
            curve: Some(0.55),
            started: Instant::now(),
        };
        use chrono::TimeZone;
        let now = Local
            .with_ymd_and_hms(2026, 11, 29, 1, 0, 0)
            .single()
            .unwrap();
        let mut state = service.runtime.lock().unwrap();
        let fresh = RoomSample {
            temperature: 21.0,
            time: Utc::now(),
        };
        let mut entry = sample_decision_log();
        let mut config = service.config.clone();
        outer_heating(
            &config,
            &mut state,
            &sample,
            Some(fresh),
            None,
            now,
            &mut entry,
        )
        .unwrap();
        assert!(state.heating_off && state.target_flow_c.is_none());

        sample.status = Some("Warm_Water_Compressor_active".into());
        outer_heating(&config, &mut state, &sample, None, None, now, &mut entry).unwrap();
        assert_eq!(entry.action, "hold_busy");
        sample.status = None;
        assert!(outer_heating(
            &config,
            &mut state,
            &sample,
            Some(fresh),
            None,
            now,
            &mut entry
        )
        .is_err());
        assert!(state.heating_off && state.target_flow_c.is_none());

        // In this case the only adjustment on leaving coast should be the zone.
        sample.status = Some("Heating_Compressor_active".into());
        config.model.curve_deadband = 1.0;
        let below_floor = RoomSample {
            temperature: 19.0,
            ..fresh
        };
        outer_heating(
            &config,
            &mut state,
            &sample,
            Some(below_floor),
            None,
            now,
            &mut entry,
        )
        .unwrap();
        assert!(!state.heating_off && state.inner_target(Instant::now()).is_some());
        peer.join().unwrap();
    }

    #[test]
    fn invalid_or_expired_pre_read_never_sends_a_write() {
        for reply in ["-", "ERR: timeout", "", "NaN", "done\nERR: timeout", "0.73"] {
            let (service, peer) =
                script_service(Mode::Disabled, vec![("read -f -c 700 Hc1HeatCurve", reply)]);
            let deadline = (reply == "0.73").then(|| Instant::now() - Duration::from_secs(1));
            assert!(Setting::Curve(0.55)
                .ensure_before(&service.config, deadline)
                .is_err());
            peer.join().unwrap();
        }
        let service = test_service_state(Mode::Disabled);
        for v in [f64::NAN, f64::INFINITY, 0.0, 4.01] {
            assert!(Setting::Curve(v).fields().is_err());
        }
        assert_eq!(service.config.baseline.z1_op_mode, "auto");
    }

    #[tokio::test]
    async fn kill_http_is_not_a_resume_toggle_and_expired_away_is_rejected() {
        let (service, peer) = script_service(Mode::Disabled, BASELINE_READS.to_vec());
        let response = api_kill(State(service.clone())).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["mode"], "disabled");
        assert_eq!(body["write_scope"], "heating_only");
        assert_eq!(body["handback_pending"], false);
        let response = api_mode_away(
            State(service.clone()),
            Json(AwayRequest {
                return_at: Utc::now() - chrono::TimeDelta::minutes(1),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        peer.join().unwrap();
        fs::remove_file(&service.config.state_file).unwrap();
    }

    #[test]
    fn stop_drains_inflight_adjustment_and_rejects_later_modes() {
        let mut script = vec![
            ("read -f -c 700 Hc1ActualFlowTempDesired", "30"),
            ("read -f -c 700 Hc1HeatCurve", "0.55"),
            ("read -f -c 700 DisplayedOutsideTemp", "5"),
            ("read -f -c 700 Z1OpMode", "night"),
            (
                "read -f -c hmu RunDataStatuscode",
                "Heating_Compressor_active",
            ),
            ("read -f -c hmu Status01", "32;28;-;-;-;on"),
            ("read -f -c 700 Hc1HeatCurve", "0.55"),
            ("write -c 700 Hc1HeatCurve 0.75", "done"),
            ("read -f -c 700 Hc1HeatCurve", "0.75"),
            ("read -f -c 700 Hc1HeatCurve", "0.75"),
            ("write -c 700 Hc1HeatCurve 0.55", "done"),
        ];
        script.extend([
            BASELINE_READS[0],
            BASELINE_READS[1],
            ("read -f -c 700 Z1OpMode", "night"),
            ("write -c 700 Z1OpMode auto", "done"),
            BASELINE_READS[2],
        ]);
        let (write_started, started) = std::sync::mpsc::channel();
        let (send_ack, ack) = std::sync::mpsc::channel();
        let (port, peer) = ebus_script_with_hook(script, move |cmd| {
            if cmd == "write -c 700 Hc1HeatCurve 0.75" {
                write_started.send(()).unwrap();
                ack.recv_timeout(Duration::from_secs(2)).unwrap();
            }
        });
        let mut service = test_service_state(Mode::Occupied);
        service.config.ebusd_port = port;
        {
            let mut state = service.runtime.lock().unwrap();
            state.target_flow_c = Some(34.0);
            state.target_deadline = Some(Instant::now() + Duration::from_secs(30));
        }
        let writing = service.clone();
        let inner = thread::spawn(move || run_inner_cycle(&writing).unwrap());
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        service.stopping.store(true, Ordering::Release);
        assert!(
            service.runtime.try_lock().is_err(),
            "write must hold the gate until verified"
        );
        let shutdown = service.clone();
        let stop = thread::spawn(move || {
            let mut state = shutdown.runtime.lock().unwrap();
            assert!(set_mode(&shutdown, &mut state, Mode::Occupied, None, "late HTTP").is_err());
            recover_if_needed(&shutdown.config, &mut state, "SIGTERM").unwrap();
        });
        send_ack.send(()).unwrap();
        inner.join().unwrap();
        stop.join().unwrap();
        run_inner_cycle(&service).unwrap();
        peer.join().unwrap();
        fs::remove_file(&service.config.state_file).unwrap();
    }

    // @lat: [[tests#Adaptive heating controller#Overnight target stays at the comfort floor until waking]]
    #[test]
    fn overnight_target_is_flat_comfort_floor() {
        let config = test_config();
        let late_evening = NaiveTime::from_hms_opt(23, 0, 0).unwrap();
        let midnight = NaiveTime::from_hms_opt(0, 0, 0).unwrap();
        let prewake = NaiveTime::from_hms_opt(6, 0, 0).unwrap();
        let waking = NaiveTime::from_hms_opt(7, 0, 0).unwrap();

        let expected_floor = config.model.target_leather_c - OVERNIGHT_COMFORT_FLOOR_OFFSET_C;

        // Overnight: flat at comfort floor
        let evening = overnight_target_leather(&config.model, late_evening);
        let mid = overnight_target_leather(&config.model, midnight);
        let pre = overnight_target_leather(&config.model, prewake);
        assert!((evening - expected_floor).abs() < 0.01);
        assert!((mid - expected_floor).abs() < 0.01);
        assert!((pre - expected_floor).abs() < 0.01);

        // Waking: steps to midband target
        let wake = overnight_target_leather(&config.model, waking);
        assert!((wake - config.model.target_leather_c).abs() < 0.01);
    }

    // @lat: [[tests#Adaptive heating controller#Overnight coast requires mild weather and headroom above the floor]]
    #[test]
    fn coast_only_when_above_floor_and_not_cold() {
        let config = test_config();
        let now = NaiveTime::from_hms_opt(1, 0, 0).unwrap();
        let target = overnight_target_leather(&config.model, now);

        // Above target + margin, mild outside => coast
        assert!(should_coast_overnight(
            &config.model,
            now,
            target + OVERNIGHT_COAST_MARGIN_C + 0.2,
            6.0,
            target,
        ));
        // Above target + margin, freezing => no coast (cold protection)
        assert!(!should_coast_overnight(
            &config.model,
            now,
            target + OVERNIGHT_COAST_MARGIN_C + 0.2,
            1.0,
            target,
        ));
        // Below target + margin => no coast (need to heat)
        assert!(!should_coast_overnight(
            &config.model,
            now,
            target + OVERNIGHT_COAST_MARGIN_C - 0.05,
            6.0,
            target,
        ));
    }

    // @lat: [[tests#Adaptive heating controller#Warm-end curve fallback uses the baseline seed]]
    #[test]
    fn warm_end_curve_uses_baseline_seed_above_setpoint() {
        let config = test_config();
        let calc = calculate_required_curve_for_target(&config, 20.5, 24.0, None, None);

        assert_eq!(calc.required_curve, Some(config.baseline.hc1_heat_curve));
        assert!(calc.suppress_inner_flow_chase);
        assert!(calc.reason.contains("warm-end fallback"));
    }

    // @lat: [[tests#Adaptive heating controller#Warm low-load curve fallback suppresses inner flow chase]]
    #[test]
    fn warm_low_load_curve_fallback_suppresses_inner_flow_chase() {
        let config = test_config();
        let mut forecast = sample_forecast_hour(14, 16.8);
        forecast.direct_radiation_w_m2 = 700.0;

        let calc = calculate_required_curve_for_target(&config, 20.5, 10.0, None, Some(&forecast));

        assert!(calc.required_flow.expect("flow") <= WARM_END_LOW_LOAD_MAX_FLOW_C);
        assert_eq!(calc.required_curve, Some(config.baseline.hc1_heat_curve));
        assert!(calc.suppress_inner_flow_chase);
        assert!(calc.reason.contains("without inner flow chase"));
    }

    #[test]
    fn cold_weather_curve_still_uses_formula() {
        let config = test_config();
        let calc = calculate_required_curve_for_target(&config, 20.5, 5.0, None, None);

        let curve = calc.required_curve.expect("curve should be present");
        assert_ne!(curve, config.baseline.hc1_heat_curve);
        assert!(!calc.reason.contains("warm-end fallback"));
    }

    // @lat: [[tests#Adaptive heating controller#Outer loop defers downward resets until flow converges]]
    #[test]
    fn outer_loop_defers_downward_curve_reset_while_flow_still_lags() {
        assert!(should_defer_outer_curve_reset(
            1.73,
            1.32,
            28.4,
            Some(26.3),
            0.5
        ));
        assert!(should_defer_outer_curve_reset(
            2.04,
            1.24,
            27.8,
            Some(24.9),
            0.5
        ));
    }

    #[test]
    fn outer_loop_allows_downward_curve_reset_once_flow_has_converged() {
        assert!(!should_defer_outer_curve_reset(
            1.73,
            1.32,
            28.4,
            Some(27.9),
            0.5
        ));
        assert!(!should_defer_outer_curve_reset(
            1.73,
            1.32,
            28.4,
            Some(28.0),
            0.5
        ));
        assert!(!should_defer_outer_curve_reset(
            1.20,
            1.32,
            28.4,
            Some(26.0),
            0.5
        ));
    }

    #[test]
    fn outer_loop_does_not_defer_when_target_equals_current_curve() {
        // When target_curve == current_curve, the condition `target < current`
        // is false, so we should NOT defer even though flow still lags.
        assert!(!should_defer_outer_curve_reset(
            1.50,
            1.50, // target equals current
            28.4,
            Some(26.0), // flow still lags
            0.5
        ));
    }

    #[test]
    fn replay_2026_04_09_morning_relearn_cycles_now_defer_resets() {
        let samples = [
            (1.52, 1.13, 28.3, 26.2),
            (1.52, 1.09, 28.3, 25.9),
            (1.62, 1.12, 28.6, 25.8),
            (1.73, 1.32, 28.4, 26.3),
            (2.04, 1.24, 27.8, 24.9),
        ];

        for (current_curve, target_curve, target_flow, flow_desired) in samples {
            assert!(should_defer_outer_curve_reset(
                current_curve,
                target_curve,
                target_flow,
                Some(flow_desired),
                0.5,
            ));
        }
    }

    #[test]
    fn battery_headroom_detects_when_signal_can_cover_dhw_event() {
        let adequacy = assess_battery_headroom(Some(3.2), Some("normal"))
            .expect("headroom signal should produce an adequacy assessment");

        assert!(adequacy.adequate_to_next_cosy);
        assert!(adequacy.discretionary_headroom_kwh > adequacy.dhw_event_kwh);
    }

    #[test]
    fn battery_headroom_detects_when_signal_is_too_low() {
        let adequacy = assess_battery_headroom(Some(1.0), Some("normal"))
            .expect("headroom signal should produce an adequacy assessment");

        assert!(!adequacy.adequate_to_next_cosy);
        assert!(adequacy.discretionary_headroom_kwh < adequacy.dhw_event_kwh);
    }

    // @lat: [[tests#Controller tariff and timer helpers#Tariff period classification follows sorted windows]]
    #[test]
    fn tariff_period_classification_sorts_windows_before_labelling() {
        let mut config = test_config();
        config.dhw.cosy_windows = vec![
            TimeWindow {
                start: "22:00".to_string(),
                end: "23:59".to_string(),
            },
            TimeWindow {
                start: "13:00".to_string(),
                end: "16:00".to_string(),
            },
            TimeWindow {
                start: "04:00".to_string(),
                end: "07:00".to_string(),
            },
        ];
        config.dhw.peak_windows = vec![TimeWindow {
            start: "16:00".to_string(),
            end: "19:00".to_string(),
        }];

        assert_eq!(
            classify_tariff_period(&config, NaiveTime::from_hms_opt(4, 30, 0).unwrap()),
            "cosy_morning"
        );
        assert_eq!(
            classify_tariff_period(&config, NaiveTime::from_hms_opt(14, 0, 0).unwrap()),
            "cosy_afternoon"
        );
        assert_eq!(
            classify_tariff_period(&config, NaiveTime::from_hms_opt(17, 0, 0).unwrap()),
            "peak"
        );
        assert_eq!(
            classify_tariff_period(&config, NaiveTime::from_hms_opt(9, 0, 0).unwrap()),
            "standard"
        );
    }

    // @lat: [[tests#Controller tariff and timer helpers#Midnight tariff-window end normalizes for runtime matching]]
    #[test]
    fn midnight_tariff_window_end_normalizes_for_runtime_matching() {
        let window = TimeWindow {
            start: "22:00".to_string(),
            end: "00:00".to_string(),
        };
        let normalized = normalized_time_window_for_runtime(&window);
        assert_eq!(normalized.start, "22:00");
        assert_eq!(normalized.end, "23:59");
        assert!(within_window(
            NaiveTime::from_hms_opt(22, 30, 0).unwrap(),
            &window
        ));
    }

    // @lat: [[tests#Adaptive heating controller#Overnight coast guard near waking]]
    #[test]
    fn overnight_coast_guard_stops_at_half_hour_prewake_boundary() {
        let config = test_config();
        let target =
            overnight_target_leather(&config.model, NaiveTime::from_hms_opt(1, 0, 0).unwrap());

        assert!(should_coast_overnight(
            &config.model,
            NaiveTime::from_hms_opt(6, 29, 0).unwrap(),
            target + OVERNIGHT_COAST_MARGIN_C,
            6.0,
            target,
        ));
        assert!(!should_coast_overnight(
            &config.model,
            NaiveTime::from_hms_opt(6, 30, 0).unwrap(),
            target + OVERNIGHT_COAST_MARGIN_C,
            6.0,
            target,
        ));
    }

    // @lat: [[tests#Adaptive heating controller#Battery headroom threshold depends on DHW mode]]
    #[test]
    fn battery_headroom_threshold_depends_on_dhw_mode() {
        let eco = assess_battery_headroom(Some(DHW_ECO_ELEC_KWH), Some("eco"))
            .expect("eco headroom should produce an adequacy assessment");
        let normal = assess_battery_headroom(Some(DHW_ECO_ELEC_KWH), Some("normal"))
            .expect("normal headroom should produce an adequacy assessment");

        assert!(eco.adequate_to_next_cosy);
        assert_eq!(eco.dhw_event_kwh, DHW_ECO_ELEC_KWH);
        assert!(!normal.adequate_to_next_cosy);
        assert_eq!(normal.dhw_event_kwh, DHW_NORMAL_ELEC_KWH);
    }

    proptest! {
        // @lat: [[tests#Adaptive heating controller#Battery headroom adequacy is monotonic]]
        #[test]
        fn battery_headroom_adequacy_is_monotonic(
            mode in prop_oneof![Just("eco"), Just("normal")],
            low in 0.0f64..6.0,
            delta in 0.0f64..6.0,
        ) {
            let high = low + delta;
            let low_assessment = assess_battery_headroom(Some(low), Some(mode))
                .expect("generated headroom should always produce an assessment");
            let high_assessment = assess_battery_headroom(Some(high), Some(mode))
                .expect("generated headroom should always produce an assessment");

            prop_assert!(
                !low_assessment.adequate_to_next_cosy || high_assessment.adequate_to_next_cosy,
                "adequacy regressed for mode={mode}, low={low}, high={high}"
            );
            prop_assert!(
                high_assessment.discretionary_headroom_kwh >= low_assessment.discretionary_headroom_kwh
            );
        }

        // @lat: [[tests#Adaptive heating controller#hours_until_time is always in 0 to 24 range]]
        #[test]
        fn hours_until_time_range(
            now_h in 0u32..24,
            now_m in 0u32..60,
            target_h in 0u32..24,
            target_m in 0u32..60,
        ) {
            let now = NaiveTime::from_hms_opt(now_h, now_m, 0).unwrap();
            let target = NaiveTime::from_hms_opt(target_h, target_m, 0).unwrap();
            let h = hours_until_time(now, target);
            prop_assert!(h >= 0.0, "hours_until_time must be non-negative: {h}");
            prop_assert!(h < 24.0, "hours_until_time must be < 24: {h}");
            if now == target {
                prop_assert!(h.abs() < 1e-9, "same time should be 0: {h}");
            }
        }

    }

    // @lat: [[tests#Adaptive heating controller#Latest DHW volume row is authoritative]]
    #[test]
    #[ignore = "requires DHW_TEST_POSTGRES_URL pointing to a disposable loopback PostgreSQL database"]
    fn dhw_latest_row_pg_fixture() {
        let url = std::env::var("DHW_TEST_POSTGRES_URL").expect("set DHW_TEST_POSTGRES_URL");
        let parsed = reqwest::Url::parse(&url).expect("valid PostgreSQL URL");
        assert!(matches!(parsed.scheme(), "postgres" | "postgresql"));
        assert!(matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]")));
        assert!(
            parsed.query().is_none(),
            "URL parameters could override the host"
        );
        let mut pg = PgClient::connect(&url, NoTls).expect("connect to loopback fixture");
        pg.batch_execute(
            "CREATE TEMP TABLE dhw (time timestamptz NOT NULL, remaining_litres double precision)",
        )
        .unwrap();
        let cutoff = Utc::now() - chrono::TimeDelta::hours(6);
        assert_eq!(
            query_latest_dhw_remaining_pg(&mut pg, cutoff).unwrap(),
            None
        );
        pg.batch_execute("INSERT INTO dhw VALUES (now() - interval '2 minutes', 25)")
            .unwrap();
        assert_eq!(
            query_latest_dhw_remaining_pg(&mut pg, cutoff).unwrap(),
            Some(25.0)
        );
        pg.batch_execute("INSERT INTO dhw VALUES ((SELECT max(time) FROM dhw), NULL)")
            .unwrap();
        assert_eq!(
            query_latest_dhw_remaining_pg(&mut pg, cutoff).unwrap(),
            None
        );
        pg.batch_execute("INSERT INTO dhw VALUES (now(), '-Infinity')")
            .unwrap();
        assert_eq!(
            query_latest_dhw_remaining_pg(&mut pg, cutoff).unwrap(),
            None
        );
        pg.batch_execute("TRUNCATE dhw; INSERT INTO dhw VALUES (now() - interval '7 hours', 25)")
            .unwrap();
        assert_eq!(
            query_latest_dhw_remaining_pg(&mut pg, cutoff).unwrap(),
            None
        );
    }

    // ----- Phase 1 coverage: pure helpers with zero prior coverage -----

    // @lat: [[tests#Adaptive heating controller#Heat curve inverse returns floor for tiny delta]]
    #[test]
    fn curve_for_flow_clamps_to_floor() {
        // When target_flow < setpoint, raw curve is negative → clamp to floor
        let c = curve_for_flow(15.0, 19.0, 5.0, 1.25);
        assert_eq!(c, CURVE_FLOOR, "negative raw curve must clamp to floor");
        // Verify without clamp it would be negative
        let delta = (19.0_f64 - 5.0).max(0.01);
        let raw = (15.0 - 19.0) / delta.powf(1.25);
        assert!(raw < 0.0, "raw curve should be negative: {raw}");
    }

    // @lat: [[tests#Adaptive heating controller#Heat curve inverse is positive for moderate conditions]]
    #[test]
    fn curve_for_flow_moderate_conditions() {
        // 30°C flow, 19°C setpoint, 5°C outside, exponent 1.25
        let c = curve_for_flow(30.0, 19.0, 5.0, 1.25);
        assert!(
            c > 0.0 && c < 2.0,
            "curve {c} should be moderate for typical winter"
        );
    }

    // @lat: [[tests#Adaptive heating controller#Round2 preserves two decimal places]]
    #[test]
    fn round2_preserves_two_decimals() {
        assert_eq!(round2(1.005), 1.0); // banker's rounding edge
        assert_eq!(round2(1.456), 1.46);
        assert_eq!(round2(0.0), 0.0);
    }

    // @lat: [[tests#Adaptive heating controller#Clamp curve stays within floor and ceiling]]
    #[test]
    fn clamp_curve_bounds() {
        assert_eq!(clamp_curve(0.05), CURVE_FLOOR);
        assert_eq!(clamp_curve(5.0), CURVE_CEILING);
        assert_eq!(clamp_curve(0.55), 0.55);
    }

    // @lat: [[tests#Adaptive heating controller#Hours until time wraps across midnight]]
    #[test]
    fn hours_until_time_wraps_midnight() {
        let t23 = NaiveTime::from_hms_opt(23, 0, 0).unwrap();
        let t01 = NaiveTime::from_hms_opt(1, 0, 0).unwrap();
        let t07 = NaiveTime::from_hms_opt(7, 0, 0).unwrap();

        // Same-day: 23→01 should be 2 hours (wraps midnight)
        let h = hours_until_time(t23, t01);
        assert!((h - 2.0).abs() < 0.01, "23:00→01:00 should be 2h, got {h}");

        // Same-day forward: 01→07 should be 6 hours
        let h = hours_until_time(t01, t07);
        assert!((h - 6.0).abs() < 0.01, "01:00→07:00 should be 6h, got {h}");

        // Identity: same time → 0 hours (not 24)
        let h = hours_until_time(t07, t07);
        assert!(h.abs() < 0.01, "same time should be 0h, got {h}");
    }

    // @lat: [[tests#Adaptive heating controller#Solar irradiance conversion is non-negative]]
    #[test]
    fn horizontal_to_sw_vertical_non_negative() {
        assert_eq!(horizontal_to_sw_vertical(0.0), 0.0);
        assert_eq!(horizontal_to_sw_vertical(-10.0), 0.0);
        assert!((horizontal_to_sw_vertical(100.0) - 70.0).abs() < 0.01);
    }

    // @lat: [[tests#Adaptive heating controller#Waking hours detection respects boundaries]]
    #[test]
    fn is_waking_hours_boundaries() {
        let model = test_config().model; // 07:00–23:00
        let t0659 = NaiveTime::from_hms_opt(6, 59, 0).unwrap();
        let t0700 = NaiveTime::from_hms_opt(7, 0, 0).unwrap();
        let t2259 = NaiveTime::from_hms_opt(22, 59, 0).unwrap();
        let t2300 = NaiveTime::from_hms_opt(23, 0, 0).unwrap();

        assert!(!is_waking_hours(&model, t0659));
        assert!(is_waking_hours(&model, t0700));
        assert!(is_waking_hours(&model, t2259));
        assert!(!is_waking_hours(&model, t2300)); // end is exclusive
    }

    // @lat: [[tests#Adaptive heating controller#DHW energy estimate depends on mode]]
    #[test]
    fn estimate_dhw_event_kwh_depends_on_mode() {
        assert_eq!(estimate_dhw_event_kwh(Some("eco")), DHW_ECO_ELEC_KWH);
        assert_eq!(estimate_dhw_event_kwh(Some("Eco")), DHW_ECO_ELEC_KWH);
        assert_eq!(estimate_dhw_event_kwh(Some("normal")), DHW_NORMAL_ELEC_KWH);
        assert_eq!(estimate_dhw_event_kwh(None), DHW_NORMAL_ELEC_KWH);
    }

    // @lat: [[tests#Adaptive heating controller#parse_f64 handles success error and non-numeric]]
    #[test]
    fn parse_f64_handles_success_error_and_non_numeric() {
        assert_eq!(parse_f64(Ok("3.14".to_string())), Some(3.14));
        assert_eq!(parse_f64(Ok(" 42 ".to_string())), Some(42.0));
        assert_eq!(parse_f64(Ok("not_a_number".to_string())), None);
        assert_eq!(parse_f64(Err(anyhow::anyhow!("read error"))), None);
    }

    // @lat: [[tests#Adaptive heating controller#parse_time accepts valid rejects invalid]]
    #[test]
    fn parse_time_accepts_valid_rejects_invalid() {
        assert_eq!(
            parse_time("07:00"),
            Some(NaiveTime::from_hms_opt(7, 0, 0).unwrap())
        );
        assert_eq!(
            parse_time("23:59"),
            Some(NaiveTime::from_hms_opt(23, 59, 0).unwrap())
        );
        assert_eq!(parse_time("24:00"), None);
        assert_eq!(parse_time("garbage"), None);
        assert_eq!(parse_time(""), None);
    }

    // @lat: [[tests#Adaptive heating controller#within_window classifies in-window out-of-window and bad input]]
    #[test]
    fn within_window_classifies_correctly() {
        let noon = NaiveTime::from_hms_opt(12, 0, 0).unwrap();
        let w = TimeWindow {
            start: "10:00".to_string(),
            end: "14:00".to_string(),
        };
        assert!(within_window(noon, &w));

        let early = NaiveTime::from_hms_opt(9, 0, 0).unwrap();
        assert!(!within_window(early, &w));

        // Exact boundaries: start inclusive, end inclusive
        let at_start = NaiveTime::from_hms_opt(10, 0, 0).unwrap();
        let at_end = NaiveTime::from_hms_opt(14, 0, 0).unwrap();
        assert!(within_window(at_start, &w));
        assert!(within_window(at_end, &w));

        // Bad window strings → false
        let bad = TimeWindow {
            start: "bad".to_string(),
            end: "14:00".to_string(),
        };
        assert!(!within_window(noon, &bad));
    }

    // @lat: [[tests#Adaptive heating controller#sorted_cosy_windows returns windows in time order]]
    #[test]
    fn sorted_cosy_windows_returns_time_order() {
        let mut config = test_config();
        config.dhw.cosy_windows = vec![
            TimeWindow {
                start: "13:00".to_string(),
                end: "16:00".to_string(),
            },
            TimeWindow {
                start: "04:00".to_string(),
                end: "07:00".to_string(),
            },
        ];
        let sorted = sorted_cosy_windows(&config);
        assert_eq!(sorted[0].start, "04:00");
        assert_eq!(sorted[1].start, "13:00");
    }

    // @lat: [[tests#Adaptive heating controller#Forecast cache fetches requested hour from API response]]
    #[test]
    fn forecast_cache_fetches_requested_hour_from_api_response() {
        let mut config = test_config();
        config.model.forecast_cache_secs = 3600;
        config.model.forecast_url = serve_json_once(
            r#"{"hourly":{"time":["2026-04-05T04:00","2026-04-05T05:00"],"temperature_2m":[6.5,7.0],"relative_humidity_2m":[81.0,79.0],"direct_radiation":[0.0,120.0]}}"#,
        );
        let client = Client::builder().build().expect("forecast client");
        let cache = Arc::new(Mutex::new(None));

        let forecast = get_forecast_for_hour(&client, &config, &cache, forecast_time(5))
            .expect("matching forecast hour should be returned from fetched cache");

        assert_eq!(forecast.time, "2026-04-05T05:00");
        assert_eq!(forecast.temperature_c, 7.0);
        assert_eq!(forecast.humidity_pct, 79.0);
        assert_eq!(forecast.direct_radiation_w_m2, 120.0);
        assert_eq!(cache.lock().unwrap().as_ref().unwrap().hours.len(), 2);
    }

    // @lat: [[tests#Adaptive heating controller#Forecast refresh failure rejects stale or wrong-day cache]]
    #[test]
    fn forecast_refresh_failure_does_not_use_stale_cache_or_same_hour_yesterday() {
        let mut config = test_config();
        config.model.forecast_cache_secs = 60;
        config.model.forecast_url = serve_json_once("{}");
        let client = Client::builder().no_proxy().build().unwrap();
        let cache = Arc::new(Mutex::new(Some(ForecastCache {
            hours: vec![ForecastHour {
                time: "2026-04-05T04:00".into(),
                temperature_c: 6.5,
                humidity_pct: 80.0,
                direct_radiation_w_m2: 0.0,
            }],
            fetched_at: Instant::now() - Duration::from_secs(120),
        })));
        assert!(get_forecast_for_hour(&client, &config, &cache, forecast_time(4)).is_none());
        cache.lock().unwrap().as_mut().unwrap().fetched_at = Instant::now();
        config.model.forecast_url = serve_json_once("{}");
        let tomorrow = forecast_time(4) + chrono::TimeDelta::days(1);
        assert!(get_forecast_for_hour(&client, &config, &cache, tomorrow).is_none());
    }

    // @lat: [[tests#Adaptive heating controller#Forecast branch uses forecast temperature and solar]]
    #[test]
    fn forecast_branch_uses_forecast_temp_and_solar() {
        let config = test_config();
        let forecast_no_sun = ForecastHour {
            time: "2025-01-15T10:00".to_string(),
            temperature_c: 2.0,
            humidity_pct: 80.0,
            direct_radiation_w_m2: 0.0,
        };
        let forecast_sunny = ForecastHour {
            time: "2025-01-15T10:00".to_string(),
            temperature_c: 2.0,
            humidity_pct: 80.0,
            direct_radiation_w_m2: 200.0,
        };

        // With forecast (no sun): should use forecast temp (2.0), not the live temp (10.0)
        let with_fc =
            calculate_required_curve_for_target(&config, 20.5, 10.0, None, Some(&forecast_no_sun));
        // With forecast (sunny): same temp but solar gain reduces heating need
        let with_fc_sunny =
            calculate_required_curve_for_target(&config, 20.5, 10.0, None, Some(&forecast_sunny));
        // Without forecast: uses live temp (10.0)
        let without_fc = calculate_required_curve_for_target(&config, 20.5, 10.0, None, None);

        // --- Effective outside and solar are derived from forecast, not live ---
        assert_eq!(with_fc.forecast_outside_c, Some(2.0));
        assert_eq!(with_fc.forecast_solar_w_m2, Some(0.0));
        assert!(
            with_fc.reason.contains("forecast"),
            "reason should cite forecast source"
        );

        // Sunny forecast applies horizontal_to_sw_vertical: 200 * 0.7 = 140
        assert_eq!(with_fc_sunny.forecast_solar_w_m2, Some(140.0));

        // Without forecast: falls back to live outside temp, zero solar
        assert_eq!(without_fc.forecast_outside_c, Some(10.0));
        assert_eq!(without_fc.forecast_solar_w_m2, Some(0.0));
        assert!(
            without_fc.reason.contains("live"),
            "reason should cite live source"
        );

        // Forecast vs live should produce different curves (different effective outside)
        let fc_curve = with_fc
            .required_curve
            .expect("forecast curve should be present");
        let live_curve = without_fc
            .required_curve
            .expect("live curve should be present");
        assert!(
            (fc_curve - live_curve).abs() > f64::EPSILON,
            "forecast curve ({fc_curve}) and live curve ({live_curve}) should differ \
             because effective outside temperatures differ"
        );

        // Solar gain should produce a different (lower) required flow than no-sun
        // at the same temperature
        let fc_flow = with_fc
            .required_flow
            .expect("no-sun flow should be present");
        let fc_sunny_flow = with_fc_sunny
            .required_flow
            .expect("sunny flow should be present");
        assert!(
            fc_sunny_flow < fc_flow,
            "sunny flow ({fc_sunny_flow}) should be less than no-sun flow ({fc_flow}) \
             because solar gain offsets heating need"
        );
    }

    // @lat: [[tests#Adaptive heating controller#Default configuration values are sane]]
    #[test]
    fn default_config_smoke_test() {
        let config = default_config();
        assert_eq!(config.ebusd_port, 8888);
        assert_eq!(config.postgres.conninfo_env, "TIMESCALEDB_CONNINFO");
        assert_eq!(config.baseline.hc1_heat_curve, 0.55);
        assert_eq!(config.baseline.z1_day_temp, 21.0);
        assert_eq!(config.baseline.z1_night_temp, 19.0);
        assert_eq!(config.baseline.hwc_temp_desired, 45.0);
        assert_eq!(config.control_every_seconds, 900);
        assert_eq!(config.sample_every_seconds, 60);
        assert_eq!(config.dhw.charge_trigger_c, 40.0);
        assert_eq!(config.dhw.target_c, 45.0);
        assert!(config.model.target_leather_c > 18.0 && config.model.target_leather_c < 25.0);
        assert!(config.model.setpoint_c > 15.0 && config.model.setpoint_c < 25.0);
        assert!(config.model.default_delta_t_c > 0.0);
    }

    // ── Write-contract tests (migration regression) ────────────────────────

    // @lat: [[tests#Adaptive heating write contracts#Decision PostgreSQL row maps tags and boolean fields correctly]]
    #[test]
    fn decision_postgres_row_maps_tags_and_boolean_fields() {
        let entry = sample_decision_log();

        let row = decision_write_row(&entry);
        assert_eq!(row.mode, "monitoronly");
        assert_eq!(row.action, "hold_curve");
        assert_eq!(row.tariff, "off_peak");
        assert_eq!(row.battery_adequate_to_next_cosy, Some(1.0));
        assert_eq!(row.battery_headroom_to_next_cosy_kwh, Some(1.25));
        assert_eq!(row.aldora_temp_c, None);
    }

    #[test]
    fn decision_postgres_row_preserves_false_and_none_boolean_states() {
        let mut false_entry = sample_decision_log();
        false_entry.battery_adequate_to_next_cosy = Some(false);
        let false_row = decision_write_row(&false_entry);
        assert_eq!(
            false_row.battery_adequate_to_next_cosy,
            Some(0.0),
            "false battery adequacy must map to FLOAT8 0.0"
        );

        let mut none_entry = sample_decision_log();
        none_entry.battery_adequate_to_next_cosy = None;
        let none_row = decision_write_row(&none_entry);
        assert_eq!(
            none_row.battery_adequate_to_next_cosy, None,
            "missing battery adequacy must stay NULL rather than being coerced"
        );
    }

    // @lat: [[tests#Adaptive heating write contracts#Decision PostgreSQL row keeps whole-second precision]]
    #[test]
    fn decision_postgres_row_keeps_whole_second_precision() {
        let entry = sample_decision_log();

        let row = decision_write_row(&entry);
        assert_eq!(row.ts.timestamp(), entry.ts.timestamp());
        assert_eq!(row.ts.timestamp_subsec_nanos(), 0);
    }

    fn sample_decision_log() -> DecisionLog {
        DecisionLog {
            ts: chrono::Utc::now(),
            mode: Mode::MonitorOnly,
            tariff_period: "off peak".to_string(),
            leather_temp_c: Some(20.5),
            aldora_temp_c: None,
            outside_temp_c: Some(5.0),
            hwc_storage_temp_c: None,
            dhw_t1_c: None,
            hwc_mode: None,
            battery_soc_pct: None,
            battery_power_w: None,
            battery_home_w: None,
            battery_headroom_to_next_cosy_kwh: Some(1.25),
            battery_adequate_to_next_cosy: Some(true),
            run_status: None,
            compressor_util: None,
            elec_consumption_w: Some(800.0),
            yield_power_kw: None,
            flow_desired_c: Some(35.0),
            flow_actual_c: None,
            return_actual_c: None,
            curve_before: Some(0.45),
            curve_after: Some(0.50),
            target_flow_c: Some(35.0),
            forecast_outside_c: None,
            forecast_solar_w_m2: None,
            model_required_mwt: Some(32.0),
            model_required_flow: Some(35.0),
            model_required_curve: Some(0.48),
            action: "hold curve".to_string(),
            reason: "n/a".to_string(),
            write_results: vec![],
        }
    }

    fn real_pg_conninfo() -> Option<String> {
        std::env::var("TIMESCALEDB_CONNINFO").ok()
    }

    // @lat: [[tests#Adaptive heating write contracts#Real PostgreSQL decision insert includes explicit timestamp]]
    #[test]
    #[ignore]
    fn pg_decision_insert_includes_explicit_timestamp() {
        let Some(conninfo) = real_pg_conninfo() else {
            eprintln!("skipping: TIMESCALEDB_CONNINFO not set");
            return;
        };
        let mut pg = pg_client(&conninfo).expect("connect to real PostgreSQL");
        pg.batch_execute("BEGIN").expect("begin transaction");

        let entry = sample_decision_log();
        write_postgres_decision_with_client(&mut pg, &entry).expect("insert decision row");

        let row = pg
            .query_one(
                "SELECT time FROM adaptive_heating_mvp WHERE mode = $1 AND action = $2 AND tariff = $3 ORDER BY time DESC LIMIT 1",
                &[&"monitoronly", &"hold_curve", &"off_peak"],
            )
            .expect("read back inserted decision row");
        let time: chrono::DateTime<chrono::Utc> = row.get(0);
        let age = chrono::Utc::now() - time;
        assert!(
            age.num_seconds() < 10,
            "inserted row must be recent, age={age}"
        );

        pg.batch_execute("ROLLBACK").expect("rollback transaction");
    }

    // @lat: [[tests#Adaptive heating write contracts#Real PostgreSQL decision insert preserves column types and values]]
    #[test]
    #[ignore]
    fn pg_decision_insert_preserves_column_types_and_values() {
        let Some(conninfo) = real_pg_conninfo() else {
            eprintln!("skipping: TIMESCALEDB_CONNINFO not set");
            return;
        };
        let mut pg = pg_client(&conninfo).expect("connect to real PostgreSQL");
        pg.batch_execute("BEGIN").expect("begin transaction");

        let entry = sample_decision_log();
        write_postgres_decision_with_client(&mut pg, &entry).expect("insert decision row");

        let row = pg
            .query_one(
                "SELECT mode, action, tariff, leather_temp_c, \"battery_headroom_to_next_cosy_kwh\", battery_adequate_to_next_cosy, elec_consumption_w, flow_desired_c, curve_before, curve_after, target_flow_c, model_required_mwt, model_required_flow, model_required_curve FROM adaptive_heating_mvp WHERE mode = $1 AND action = $2 AND tariff = $3 ORDER BY time DESC LIMIT 1",
                &[&"monitoronly", &"hold_curve", &"off_peak"],
            )
            .expect("read back typed decision row");

        let mode: String = row.get(0);
        let action: String = row.get(1);
        let tariff: String = row.get(2);
        let leather_temp_c: f64 = row.get(3);
        let battery_headroom: f64 = row.get(4);
        let battery_ok: f64 = row.get(5);
        let elec_consumption_w: f64 = row.get(6);
        let flow_desired_c: f64 = row.get(7);
        let curve_before: f64 = row.get(8);
        let curve_after: f64 = row.get(9);
        let target_flow_c: f64 = row.get(10);
        let model_required_mwt: f64 = row.get(11);
        let model_required_flow: f64 = row.get(12);
        let model_required_curve: f64 = row.get(13);

        assert_eq!(mode, "monitoronly");
        assert_eq!(action, "hold_curve");
        assert_eq!(tariff, "off_peak");
        assert!((leather_temp_c - 20.5).abs() < f64::EPSILON);
        assert!((battery_headroom - 1.25).abs() < f64::EPSILON);
        assert!((battery_ok - 1.0).abs() < f64::EPSILON);
        assert!((elec_consumption_w - 800.0).abs() < f64::EPSILON);
        assert!((flow_desired_c - 35.0).abs() < f64::EPSILON);
        assert!((curve_before - 0.45).abs() < f64::EPSILON);
        assert!((curve_after - 0.50).abs() < f64::EPSILON);
        assert!((target_flow_c - 35.0).abs() < f64::EPSILON);
        assert!((model_required_mwt - 32.0).abs() < f64::EPSILON);
        assert!((model_required_flow - 35.0).abs() < f64::EPSILON);
        assert!((model_required_curve - 0.48).abs() < f64::EPSILON);

        pg.batch_execute("ROLLBACK").expect("rollback transaction");
    }

    // @lat: [[tests#Adaptive heating write contracts#Room temp field routing matches TSDB reader contract]]
    #[test]
    fn room_temp_field_routing_matches_tsdb_reader_contract() {
        assert_eq!(latest_topic_field("emon/emonth2_23/temperature"), "value");
        assert_eq!(latest_topic_field("zigbee2mqtt/Leather"), "temperature");
        assert_eq!(
            latest_topic_field("zigbee2mqtt/aldora_temp_humid"),
            "temperature"
        );

        assert_eq!(
            latest_topic_pg_route("emon/emonth2_23/temperature"),
            Some(LatestTopicPgRoute::EmonthColumn {
                column: "temperature"
            })
        );
        assert_eq!(
            latest_topic_pg_route("zigbee2mqtt/Leather"),
            Some(LatestTopicPgRoute::ZigbeeTemperature { device: "Leather" })
        );
    }

    // @lat: [[tests#Adaptive heating write contracts#Latest topic routing covers Tesla and Multical sources]]
    #[test]
    fn latest_topic_routing_covers_tesla_and_multical_sources() {
        assert_eq!(
            latest_topic_pg_route("emon/tesla/soc_pct"),
            Some(LatestTopicPgRoute::TeslaColumn { column: "soc_pct" })
        );
        assert_eq!(
            latest_topic_pg_route("emon/multical/dhw_t1"),
            Some(LatestTopicPgRoute::MulticalColumn { column: "dhw_t1" })
        );
        assert_eq!(
            latest_topic_pg_route("emon/multical/dhw_volume_V1"),
            Some(LatestTopicPgRoute::MulticalColumn {
                column: "dhw_volume_v1"
            })
        );
        assert_eq!(latest_topic_pg_route("unsupported/topic"), None);
    }

    // @lat: [[tests#Adaptive heating write contracts#DHW T1 query uses value field]]
    #[test]
    fn dhw_t1_field_is_value() {
        assert_eq!(
            latest_measurement_pg_route("emon", "dhw_t1"),
            LatestMeasurementPgRoute::MulticalColumn { column: "dhw_t1" }
        );
        assert_eq!(
            latest_measurement_pg_route("emon", "dhw_volume_V1"),
            LatestMeasurementPgRoute::MulticalColumn {
                column: "dhw_volume_v1"
            }
        );
    }

    // @lat: [[tests#Adaptive heating write contracts#Measurement routing covers ebusd_poll and direct tables]]
    #[test]
    fn measurement_routing_covers_ebusd_poll_and_direct_tables() {
        assert_eq!(
            latest_measurement_pg_route("ebusd_poll", "FlowTemp"),
            LatestMeasurementPgRoute::EbusdPollValue { field: "FlowTemp" }
        );
        assert_eq!(
            latest_measurement_pg_route("ct_monitor", "P3"),
            LatestMeasurementPgRoute::DirectTableColumn {
                table: "ct_monitor",
                column: "P3"
            }
        );
    }

    #[test]
    fn measurement_routing_keeps_non_dhw_emon_fields_off_multical() {
        assert_eq!(
            latest_measurement_pg_route("emon", "temperature"),
            LatestMeasurementPgRoute::DirectTableColumn {
                table: "emon",
                column: "temperature"
            },
            "non-DHW emon fields must not be rerouted into multical"
        );
    }

    // @lat: [[tests#Adaptive heating write contracts#Controller resolves PostgreSQL conninfo from configured env name]]
    #[test]
    fn resolve_postgres_conninfo_uses_configured_env_name() {
        let _guard = env_lock().lock().unwrap();
        let mut config = test_config();
        config.postgres.conninfo_env = "TEST_ADAPTIVE_HEATING_CONNINFO".to_string();
        unsafe {
            std::env::remove_var("TIMESCALEDB_CONNINFO");
            std::env::set_var("TEST_ADAPTIVE_HEATING_CONNINFO", "host=test dbname=energy");
        }

        let conninfo = resolve_postgres_conninfo(&config).expect("configured env should resolve");
        assert_eq!(conninfo, "host=test dbname=energy");

        unsafe {
            std::env::remove_var("TEST_ADAPTIVE_HEATING_CONNINFO");
        }
    }

    // @lat: [[tests#Adaptive heating write contracts#Missing controller PostgreSQL conninfo names the expected env]]
    #[test]
    fn resolve_postgres_conninfo_error_names_missing_env() {
        let _guard = env_lock().lock().unwrap();
        let mut config = test_config();
        config.postgres.conninfo_env = "TEST_MISSING_ADAPTIVE_HEATING_CONNINFO".to_string();
        unsafe {
            std::env::remove_var("TEST_MISSING_ADAPTIVE_HEATING_CONNINFO");
        }

        let err = resolve_postgres_conninfo(&config).expect_err("missing env should error");
        let message = format!("{err:#}");
        assert!(message.contains("TEST_MISSING_ADAPTIVE_HEATING_CONNINFO"));
        assert!(message.contains("missing postgres conninfo env"));
    }

    // @lat: [[tests#Adaptive heating write contracts#Controller lookback cutoff supports minute hour and day windows]]
    #[test]
    fn lookback_cutoff_supports_minute_hour_and_day_units() {
        let now = Utc::now();

        let minute_age = now - lookback_cutoff("-15m").expect("minutes lookback should parse");
        let hour_age = now - lookback_cutoff("-2h").expect("hours lookback should parse");
        let day_age = now - lookback_cutoff("-7d").expect("days lookback should parse");

        assert!((minute_age.num_seconds() - 15 * 60).abs() <= 1);
        assert!((hour_age.num_seconds() - 2 * 60 * 60).abs() <= 1);
        assert!((day_age.num_seconds() - 7 * 24 * 60 * 60).abs() <= 1);
    }

    // @lat: [[tests#Adaptive heating write contracts#Controller lookback cutoff rejects malformed windows]]
    #[test]
    fn lookback_cutoff_rejects_malformed_windows() {
        for bad in ["15m", "-15x", "-xh", "", "-"] {
            let err = lookback_cutoff(bad).expect_err("malformed lookback should error");
            let message = format!("{err:#}");
            assert!(
                message.contains(bad) || message.contains("unsupported lookback"),
                "error should preserve bad input context: {message}"
            );
        }
    }

    // @lat: [[tests#Adaptive heating write contracts#Controller quoted identifiers wrap simple column names]]
    #[test]
    fn quoted_identifier_wraps_simple_names() {
        assert_eq!(quoted_identifier("temperature"), "\"temperature\"");
        assert_eq!(quoted_identifier("soc_pct"), "\"soc_pct\"");
    }

    // @lat: [[tests#Adaptive heating write contracts#Controller quoted identifiers escape embedded quotes]]
    #[test]
    fn quoted_identifier_escapes_embedded_quotes() {
        assert_eq!(
            quoted_identifier("bad\"name"),
            "\"bad\"\"name\"",
            "embedded double quotes must be doubled inside quoted SQL identifiers"
        );
    }

    // @lat: [[tests#Adaptive heating write contracts#Unsupported latest topic routes fail before PostgreSQL connect]]
    #[test]
    fn unsupported_latest_topic_route_fails_before_postgres_connect() {
        let err =
            query_latest_topic_value_pg("host=definitely-invalid", "unsupported/topic", "-2h")
                .expect_err("unsupported topic should fail before any PostgreSQL connect attempt");
        let message = format!("{err:#}");

        assert!(message.contains("unsupported PostgreSQL topic route"));
        assert!(
            !message.contains("connect postgres"),
            "route failure should happen before any connection attempt: {message}"
        );
    }

    // @lat: [[tests#Adaptive heating write contracts#Unsupported latest topic route errors name the offending topic]]
    #[test]
    fn unsupported_latest_topic_route_error_names_topic() {
        let topic = "unsupported/topic";
        let err = query_latest_topic_value_pg("host=definitely-invalid", topic, "-2h")
            .expect_err("unsupported topic should produce a route error");
        let message = format!("{err:#}");

        assert!(message.contains(topic));
        assert!(message.contains("unsupported PostgreSQL topic route"));
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "adaptive_heating_mvp=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Run);
    let mut config = load_config(&cli.config)?;
    let _writer = if matches!(command, Commands::Status { .. }) {
        None
    } else {
        validate_baseline(&config)?;
        Some(lock_controller(&config)?)
    };

    match command {
        Commands::RestoreBaseline | Commands::RecoverBaseline => {
            let mut state = load_runtime_state(&config.state_file)?;
            let results = if matches!(command, Commands::RestoreBaseline) {
                handback(&config, &mut state, Mode::Disabled, "CLI heating handback")?
            } else {
                recover_if_needed(&config, &mut state, "post-exit heating recovery")?
            };
            if !results.is_empty() {
                for line in results {
                    println!("{line}");
                }
                if let Some(verified_at) = state.verified_at {
                    println!("heating_baseline_verified_at={verified_at}");
                }
            }
            return Ok(());
        }
        Commands::Status { human } => {
            resolve_postgres_conninfo(&config)?;
            let state = load_runtime_state(&config.state_file)?;
            let config_clone = config.clone();
            let snapshot = std::thread::spawn(move || build_status_snapshot(&config_clone, state))
                .join()
                .map_err(|_| anyhow!("status snapshot thread panicked"))?;
            if human {
                println!("Adaptive heating status");
                println!("-----------------------");
                println!("mode: {:?}", snapshot.runtime.mode);
                println!("last_reason: {}", snapshot.runtime.last_reason);
                let status = StatusResponse::from(&snapshot.runtime);
                println!("write_scope: {}", status.write_scope);
                println!("handback_pending: {}", status.handback_pending);
                if let Some(at) = status.verified_at {
                    println!("verified_at: {at}");
                }
                if let Some(v) = snapshot.heating.current_curve {
                    println!("current_curve: {:.2}", v);
                }
                if let Some(v) = snapshot.heating.target_flow_c {
                    println!("target_flow_c: {:.1}", v);
                }
                if let Some(v) = snapshot.heating.actual_flow_desired_c {
                    println!("actual_flow_desired_c: {:.1}", v);
                }
                if let Some(v) = snapshot.heating.actual_flow_c {
                    println!("actual_flow_c: {:.1}", v);
                }
                if let Some(v) = snapshot.heating.return_c {
                    println!("return_c: {:.1}", v);
                }
                if let Some(v) = snapshot.heating.outside_c {
                    println!("outside_c: {:.1}", v);
                }
                if let Some(v) = snapshot.heating.leather_c {
                    println!("leather_c: {:.1}", v);
                }
                if let Some(v) = snapshot.heating.aldora_c {
                    println!("aldora_c: {:.1}", v);
                }
                if let Some(ref v) = snapshot.heating.run_status {
                    println!("run_status: {v}");
                }
                if let Some(v) = snapshot.dhw.t1_c {
                    println!("dhw_t1_c: {:.1}", v);
                }
                if let Some(v) = snapshot.dhw.hwc_storage_c {
                    println!("hwc_storage_c: {:.1}", v);
                }
                if let Some(v) = snapshot.dhw.battery_soc_pct {
                    println!("battery_soc_pct: {:.1}", v);
                }
                if let Some(v) = snapshot.dhw.battery_power_w {
                    println!("battery_power_w: {:.0}", v);
                }
                if let Some(v) = snapshot.dhw.battery_home_w {
                    println!("battery_home_w: {:.0}", v);
                }
                if let Some(v) = snapshot.dhw.battery_headroom_to_next_cosy_kwh {
                    println!("battery_headroom_to_next_cosy_kwh: {:.2}", v);
                }
                if snapshot.warnings.is_empty() {
                    println!("warnings: none");
                } else {
                    println!("warnings:");
                    for warning in &snapshot.warnings {
                        println!("- {warning}");
                    }
                }
            } else {
                println!("{}", toml::to_string_pretty(&snapshot)?);
            }
            return Ok(());
        }
        Commands::Run => {}
    }

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut initial = load_runtime_state(&config.state_file)?;
    match recover_if_needed(
        &config,
        &mut initial,
        "startup recovery; explicit activation required",
    ) {
        Ok(results) => {
            for result in results {
                info!("startup: {result}");
            }
        }
        Err(error) => error!("startup is passive; recovery pending: {error:#}"),
    }

    validate_control_config(&config)?;
    resolve_postgres_conninfo(&config)?;

    // Validate thermal solver is working (geometry loads OK)
    match heatpump_analysis::thermal::bisect_mwt_for_room("leather", 20.5, 5.0, 0.0, 0.0) {
        Ok(Some(mwt)) => info!(
            "thermal solver OK: leather 20.5°C at 5°C outside → MWT {:.1}°C",
            mwt
        ),
        Ok(None) => warn!("thermal solver: leather 20.5°C not achievable at 5°C (unexpected)"),
        Err(e) => anyhow::bail!("thermal solver failed to load geometry: {}", e),
    }

    // Load tariff window structure from Octopus API (cached; refreshed when >12 h old).
    // Replaces the TOML fallback cosy_windows with account-derived times.
    let tariff_path = config.tariff_cache_path.clone();
    let tariff_windows = tokio::task::spawn_blocking(move || {
        CachedTariffWindows::load_or_fetch(&tariff_path, Duration::from_secs(12 * 3600))
    })
    .await
    .context("join tariff window lookup")?;
    match tariff_windows {
        Ok(windows) => {
            info!(
                "tariff windows: {} Cosy, {} peak from {} (fetched {})",
                windows.cosy_windows.len(),
                windows.peak_windows.len(),
                windows.tariff_code,
                windows.fetched_at.with_timezone(&Local).format("%H:%M"),
            );
            config.dhw.cosy_windows = windows
                .cosy_windows
                .into_iter()
                .map(|w| TimeWindow {
                    start: w.start,
                    end: normalize_window_end_for_runtime(&w.end),
                })
                .collect();
            config.dhw.peak_windows = windows
                .peak_windows
                .into_iter()
                .map(|w| TimeWindow {
                    start: w.start,
                    end: normalize_window_end_for_runtime(&w.end),
                })
                .collect();
        }
        Err(e) => {
            warn!("tariff window fetch failed, using TOML fallback windows: {e:#}");
        }
    }

    ensure_parent(&config.state_file)?;
    ensure_parent(&config.jsonl_log_file)?;

    let service = ServiceState {
        config: config.clone(),
        runtime: Arc::new(Mutex::new(initial)),
        stopping: Arc::new(AtomicBool::new(false)),
        ready_at: Instant::now() + Duration::from_secs(config.startup_grace_seconds),
    };

    let app = axum::Router::new()
        .route("/trial/feedback", post(feedback::handle))
        .route("/status", get(api_status))
        .route("/mode/occupied", post(api_mode_occupied))
        .route("/mode/short-absence", post(api_mode_short_absence))
        .route("/mode/away", post(api_mode_away))
        .route("/mode/disabled", post(api_mode_disabled))
        .route("/mode/monitor-only", post(api_mode_monitor_only))
        .route("/kill", post(api_kill))
        .with_state(service.clone());

    let listener = tokio::net::TcpListener::bind(&config.http_bind).await?;
    info!(
        "adaptive-heating-mvp V2 HTTP listening on {}",
        config.http_bind
    );

    let loop_state = service.clone();
    let (worker_live, worker_exited) = tokio::sync::oneshot::channel::<()>();
    let worker = std::thread::spawn(move || {
        let _worker_live = worker_live; // Dropped on exit, including panic.
        control_loop(loop_state);
    });
    let served: Result<()> = tokio::select! {
        result = async { axum::serve(listener, app).await } => result.context("serve controller API"),
        _ = term.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
        _ = worker_exited => Err(anyhow!("controller loop stopped unexpectedly")),
    };
    // Close admission first. Any in-flight write holds the runtime mutex and
    // must complete before shutdown's verified handback takes that same lock.
    service.stopping.store(true, Ordering::Release);
    worker.thread().unpark();
    tokio::task::spawn_blocking(move || {
        // Even a panic during a write must run the shutdown recovery path.
        let mut state = service
            .runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        for result in recover_if_needed(&service.config, &mut state, "service shutdown")? {
            info!("shutdown: {result}");
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("join shutdown handback")??;
    served?;

    Ok(())
}
