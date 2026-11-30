use super::*;
use std::future::Future;

const START_EVIDENCE: &str =
    "Controller verified adaptive night mode, heat curve, flow bounds, setpoints and fixed DHW";
const HANDBACK_EVIDENCE: &str =
    "Controller verified Vaillant auto mode, baseline curve and flow floor, setpoints and fixed DHW";
const CLOSE_EVIDENCE: &str = "Controller ended verified attribution before heating transition";
const FIXED_DHW_TIMER: &str = "04:00;07:00;13:00;16:00;22:00;-:-";
const DHW_TIMERS: [&str; 7] = [
    "HwcTimer_Monday",
    "HwcTimer_Tuesday",
    "HwcTimer_Wednesday",
    "HwcTimer_Thursday",
    "HwcTimer_Friday",
    "HwcTimer_Saturday",
    "HwcTimer_Sunday",
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct Cutoff {
    requested_at: DateTime<Utc>,
    adaptive_until: Option<DateTime<Utc>>,
}

impl Cutoff {
    fn new(state: &RuntimeState, live: bool) -> Self {
        let requested_at = boundary_now();
        let adaptive_until = if live && state.mode.is_active() {
            Some(requested_at)
        } else {
            state.trial_checkpoint_at
        };
        Self {
            requested_at,
            adaptive_until,
        }
    }

    fn for_open(self, mode: &str, started_at: DateTime<Utc>) -> Result<DateTime<Utc>> {
        ensure!(
            started_at <= self.requested_at,
            "ledger has a newer open period; resolve it explicitly before retrying"
        );
        let end = if mode == "adaptive" {
            // On crash/recovery the last durable verification is the most we
            // can attribute. The schema requires a strictly positive interval,
            // even when the only evidence is the instant it was opened.
            self.adaptive_until.unwrap_or(started_at)
        } else {
            self.requested_at
        };
        Ok(end.max(started_at + chrono::TimeDelta::microseconds(1)))
    }
}

fn boundary_now() -> DateTime<Utc> {
    // Ledger edges need ordering even for a retry/handback within one second.
    // Match PostgreSQL's precision rather than rounding decision-log samples.
    DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap()
}

#[derive(Clone, Copy)]
enum Close {
    Finished,
    Closed,
    AlreadyVaillant(DateTime<Utc>),
}

#[derive(Clone, Copy)]
enum PeriodMode {
    Adaptive,
    Vaillant,
}

impl PeriodMode {
    fn evidence(self) -> (&'static str, &'static str) {
        match self {
            Self::Adaptive => ("adaptive", START_EVIDENCE),
            Self::Vaillant => ("vaillant", HANDBACK_EVIDENCE),
        }
    }
}

trait Ledger {
    /// Close the current period (a ledger gap is already closed). Keep an
    /// already-verified Vaillant period on a repeated, write-free handback.
    fn close(&self, cutoff: Cutoff, keep_vaillant: bool) -> Result<Close>;
    fn open(&self, mode: PeriodMode, at: DateTime<Utc>) -> Result<()>;
}

struct PgLedger<'a>(&'a Config);

pub(super) fn bounded_pg<T, F: Future<Output = Result<T>>>(
    config: &Config,
    operation: impl FnOnce(tokio_postgres::Client) -> F,
) -> Result<T> {
    let mut config: tokio_postgres::Config = resolve_postgres_conninfo(config)?
        .parse()
        .context("parse pilot ledger conninfo")?;
    let options = format!(
        "{} -c statement_timeout=3500",
        config.get_options().unwrap_or("")
    );
    config
        .connect_timeout(Duration::from_secs(3))
        .options(&options);
    // Called from our blocking writer. Cap the entire exchange, including
    // an unreachable peer or stalled response, not just server execution.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(6), async {
            let (client, connection) = config
                .connect(NoTls)
                .await
                .context("connect pilot ledger")?;
            let driver = tokio::spawn(connection);
            let result = operation(client).await;
            driver.abort();
            result
        })
        .await
        .context("pilot PostgreSQL deadline elapsed (outcome may be unknown)")?
    });
    // In particular, do not join any stalled blocking DNS resolution.
    runtime.shutdown_background();
    result
}

impl Ledger for PgLedger<'_> {
    fn close(&self, cutoff: Cutoff, keep_vaillant: bool) -> Result<Close> {
        bounded_pg(self.0, |mut client| async move {
            let tx = client.transaction().await?;
            // Match open_period/close_period's serialization. The current
            // period cannot change between inspection and the close call.
            let study = tx.query_opt(
                "SELECT finished_at IS NOT NULL FROM pilot_trial.trial WHERE singleton FOR UPDATE",
                &[],
            )
            .await?;
            if study.is_some_and(|row| row.get::<_, bool>(0)) {
                return Ok(Close::Finished);
            }
            let open = tx
                .query_opt(
                    "SELECT started_at, mode FROM pilot_trial.period WHERE ended_at IS NULL",
                    &[],
                )
                .await?;
            let mut outcome = Close::Closed;
            if let Some(row) = open {
                let started_at: DateTime<Utc> = row.get(0);
                let mode: &str = row.get(1);
                if mode == "vaillant" && keep_vaillant {
                    outcome = Close::AlreadyVaillant(started_at);
                } else {
                    let end = cutoff.for_open(mode, started_at)?;
                    tx.query_one(
                        "SELECT started_at FROM pilot_trial.close_period($1, $2)",
                        &[&end, &CLOSE_EVIDENCE],
                    )
                    .await?;
                }
            }
            tx.commit().await?;
            Ok(outcome)
        })
        .context("close pilot ledger period")
    }

    fn open(&self, mode: PeriodMode, at: DateTime<Utc>) -> Result<()> {
        let (mode, evidence) = mode.evidence();
        bounded_pg(self.0, |mut client| async move {
            // Without an acknowledged function result we never send COMMIT.
            // If COMMIT was sent and its reply lost, recovery's close must
            // take the same row lock and will see the settled outcome.
            let tx = client.transaction().await?;
            let row = tx
                .query_one(
                    "SELECT ended_at FROM pilot_trial.open_period(
                     $1, $2, $3, NOT EXISTS (SELECT 1 FROM pilot_trial.period)
                 )",
                    &[&mode, &at, &evidence],
                )
                .await?;
            ensure!(
                row.get::<_, Option<DateTime<Utc>>>(0).is_none(),
                "pilot period already ended"
            );
            tx.commit().await?;
            Ok(())
        })
        .context("open verified pilot ledger period")
    }
}

fn verify_number(
    config: &Config,
    reg: &'static str,
    expected: f64,
    deadline: Instant,
) -> Result<()> {
    let value = ebus::read_setting(config, reg, Some(deadline))?;
    ensure!(
        value
            .parse::<f64>()
            .is_ok_and(|v| (v - expected).abs() < 0.005),
        "verify {reg}: expected {expected}, got {value:?}"
    );
    Ok(())
}

fn verify_text(
    config: &Config,
    reg: &'static str,
    expected: &str,
    deadline: Instant,
) -> Result<()> {
    let value = ebus::read_setting(config, reg, Some(deadline))?;
    ensure!(
        value == expected,
        "verify {reg}: expected {expected}, got {value:?}"
    );
    Ok(())
}

fn verify_fixed_settings(config: &Config, deadline: Instant) -> Result<()> {
    verify_number(config, "Z1DayTemp", config.baseline.z1_day_temp, deadline)?;
    verify_number(
        config,
        "Z1NightTemp",
        config.baseline.z1_night_temp,
        deadline,
    )?;
    // Same read-only evidence as scripts/verify-vaillant-period.sh;
    // these are the pilot's fixed settings, not live Octopus tariff windows.
    verify_text(config, "HwcOpMode", "auto", deadline)?;
    verify_text(config, "HwcSFMode", "auto", deadline)?;
    verify_number(config, "HwcTempDesired", 45.0, deadline)?;
    for timer in DHW_TIMERS {
        verify_text(config, timer, FIXED_DHW_TIMER, deadline)?;
    }
    Ok(())
}

fn heating_settings(config: &Config, mode: PeriodMode) -> [Setting; 3] {
    let (min_flow, zone) = match mode {
        PeriodMode::Adaptive => (MinFlow::Adaptive, ZoneMode::Night),
        PeriodMode::Vaillant => (MinFlow::Baseline, ZoneMode::Auto),
    };
    [
        Setting::Curve(config.baseline.hc1_heat_curve),
        Setting::MinFlow(min_flow),
        Setting::Zone(zone),
    ]
}

fn verify_period(config: &Config, mode: PeriodMode) -> Result<Vec<String>> {
    let deadline = Instant::now() + SAMPLE_MAX_AGE;
    verify_fixed_settings(config, deadline)?;
    let registers = heating_settings(config, mode)
        .into_iter()
        .map(|setting| {
            setting.verify(config, Some(deadline))?;
            let (register, value) = setting.fields()?;
            Ok(format!("{register}={value} (verified)"))
        })
        .collect::<Result<_>>()?;
    ensure!(Instant::now() < deadline, "pilot period readbacks expired");
    Ok(registers)
}

pub(super) struct Transition {
    pub(super) registers: Vec<String>,
    action: &'static str,
    summary: &'static str,
}

fn require_admission(service: &ServiceState) -> Result<()> {
    ensure!(
        !service.stopping.load(Ordering::Acquire),
        "controller is stopping"
    );
    Ok(())
}

pub(super) fn start(service: &ServiceState, state: &mut RuntimeState) -> Result<Transition> {
    require_admission(service)?;
    if state.mode.is_active() {
        return Ok(Transition {
            registers: vec![],
            action: "unchanged",
            summary: "Heating trial already active.",
        });
    }
    ensure!(
        Instant::now() >= service.ready_at,
        "startup grace still in effect"
    );
    ensure!(
        !state.recovery_required(),
        "complete heating handback before starting a trial"
    );
    let config = &service.config;
    let room =
        control_room_sample(config).context("activation requires fresh Leather temperature")?;
    start_with(service, state, &PgLedger(config), room)
}

fn start_with(
    service: &ServiceState,
    state: &mut RuntimeState,
    ledger: &impl Ledger,
    room: RoomSample,
) -> Result<Transition> {
    let config = &service.config;
    // Refuse to take over an unverified physical baseline. Do not perform
    // any actuator write until the ledger close commits.
    verify_period(config, PeriodMode::Vaillant)
        .context("trial requires verified Vaillant baseline")?;
    ensure!(
        room.remaining(Utc::now()).is_some(),
        "Leather sample expired before activation"
    );
    let started = Instant::now();
    let outside =
        outside_temperature(config).context("activation requires valid outdoor temperature")?;
    ensure!(outside <= 17.0, "outdoors above adaptive heating limit");
    let deadline = started + SAMPLE_MAX_AGE;
    let max_flow =
        ebus::read_setting(config, "Hc1MaxFlowTempDesired", Some(deadline))?.parse::<f64>();
    ensure!(
        max_flow.is_ok_and(|v| (19.0..=45.0).contains(&v)),
        "activation requires verified VRC 700 max heating flow at most 45°C"
    );
    verify_number(config, "Z1NightTemp", config.model.setpoint_c, deadline)?;
    let status = control_status(config)?;
    ensure!(
        heating_status(Some(&status)),
        "heat pump is busy or status is unknown: {status:?}"
    );
    let room_ttl = room
        .remaining(Utc::now())
        .context("Leather sample expired before activation")?;
    let deadline = (Instant::now() + room_ttl).min(started + SAMPLE_MAX_AGE);
    require_admission(service)?;

    // Leave a durable recovery marker even if a database commit succeeds but
    // its response is lost or the process is killed at that boundary.
    let mut pending = state.clone();
    pending.needs_handback = true;
    pending.verified_at = None;
    pending.clear_target();
    pending.last_reason = "heating trial start pending".into();
    let cutoff = Cutoff::new(state, false);
    pending.pending_ledger_close = Some(cutoff);
    persist(config, state, pending)?;
    match ledger.close(cutoff, false) {
        Ok(Close::Finished) => {
            let mut passive = state.clone();
            passive.needs_handback = false;
            passive.pending_ledger_close = None;
            passive.last_reason = "trial already finished; no settings changed".into();
            persist(config, state, passive)?;
            anyhow::bail!("The operator has finished this study; heating was not changed");
        }
        Ok(_) => (),
        Err(error) => {
            state.last_reason = format!("heating trial start unverified: {error:#}");
            return Err(error);
        }
    }
    state.pending_ledger_close = None;

    let result = (|| -> Result<Transition> {
        require_admission(service)?;
        reinitialize_ebus(config, deadline)?;

        let registers = verify_period(config, PeriodMode::Adaptive)?;
        require_admission(service)?;
        let at = boundary_now();
        let mut opening = state.clone();
        opening.trial_checkpoint_at = Some(at);
        persist(config, state, opening)?;
        ledger.open(PeriodMode::Adaptive, at)?;

        let mut active = state.clone();
        active.mode = Mode::HeatingTrial;
        active.verified_at = Some(at);
        active.last_reason = "explicit verified heating trial".into();
        persist(config, state, active)?;
        Ok(Transition {
            registers,
            action: "activated",
            summary: "Heating trial started and verified.",
        })
    })();
    match result {
        Ok(transition) => Ok(transition),
        Err(error) => {
            // Even an ambiguous adaptive open must be closed on rollback. Do
            // not open Vaillant on a failed start: the gap is intentional.
            let reason = format!("trial start failed: {error:#}");
            match handback_with(config, state, ledger, Handback::Abort, &reason) {
                Ok(_) => Err(anyhow!(
                    "{reason}; heating returned to Vaillant, attribution unverified"
                )),
                Err(recovery) => Err(anyhow!("{reason}; recovery failed: {recovery:#}")),
            }
        }
    }
}

fn persist(config: &Config, state: &mut RuntimeState, next: RuntimeState) -> Result<()> {
    save_runtime_state(&config.state_file, &next).context("persist pilot controller state")?;
    *state = next;
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum Handback {
    Live,
    Recovery,
    Abort,
}

pub(super) fn handback(
    config: &Config,
    state: &mut RuntimeState,
    kind: Handback,
    reason: &str,
) -> Result<Transition> {
    handback_with(config, state, &PgLedger(config), kind, reason)
}

fn handback_with(
    config: &Config,
    state: &mut RuntimeState,
    ledger: &impl Ledger,
    kind: Handback,
    reason: &str,
) -> Result<Transition> {
    let abort = matches!(kind, Handback::Abort);
    let unchanged = if !abort && !state.recovery_required() {
        // Idempotent retry still force-reads the plant, but does not rotate an
        // already verified period or send actuator writes when unchanged.
        verify_period(config, PeriodMode::Vaillant).ok()
    } else {
        None
    };
    let keep = unchanged.is_some();
    let cutoff = state
        .pending_ledger_close
        .unwrap_or_else(|| Cutoff::new(state, matches!(kind, Handback::Live)));

    state.mode = Mode::Disabled;
    state.away_until = None;
    state.clear_target();
    state.needs_handback = true;
    state.verified_at = None;
    state.pending_ledger_close = Some(cutoff);
    state.last_reason = format!("{reason}; handback pending");
    let marker = save_runtime_state(&config.state_file, state).context("persist handback boundary");

    let close = ledger.close(cutoff, keep);
    if close.is_ok() {
        state.pending_ledger_close = None;
        state.trial_checkpoint_at = None;
    }
    let physical = match (&close, unchanged) {
        (Ok(Close::AlreadyVaillant(_)), Some(registers)) => Ok(registers),
        (_, _) => restore_baseline(config),
    };
    state.needs_handback = physical.is_err();
    if physical.is_ok() {
        state.heating_off = false;
    }
    // Record physical and ledger status separately. In particular, if the
    // ledger was offline, keep the ORIGINAL boundary across retries/crashes.
    let mut transition = (|| -> Result<Transition> {
        let registers = physical.context("physical heating handback unverified")?;
        marker?;
        let close = close.context("heating returned to Vaillant; pilot ledger unverified")?;
        if abort {
            return Ok(Transition {
                registers,
                action: "rolled_back",
                summary: "Heating restored; attribution unverified.",
            });
        }
        let at = match close {
            Close::Finished => {
                verify_period(config, PeriodMode::Vaillant)?;
                return Ok(Transition {
                    registers,
                    action: "finished",
                    summary: "Vaillant heating verified; the study is finished.",
                });
            }
            Close::AlreadyVaillant(at) => at,
            Close::Closed => {
                verify_period(config, PeriodMode::Vaillant)
                    .context("heating returned to Vaillant; period readbacks unverified")?;
                let at = boundary_now();
                ledger
                    .open(PeriodMode::Vaillant, at)
                    .context("heating returned to Vaillant; pilot ledger unverified")?;
                at
            }
        };
        state.verified_at = Some(at);
        Ok(Transition {
            registers,
            action: if matches!(close, Close::AlreadyVaillant(_)) {
                "unchanged"
            } else {
                "handed_back"
            },
            summary: "Heating returned to Vaillant and verified.",
        })
    })();
    state.last_reason = match &transition {
        Ok(_) if abort => format!("{reason}; heating restored, attribution unverified"),
        Ok(_) => reason.into(),
        Err(error) => format!("{reason}; {error:#}"),
    };
    if let Err(error) = save_runtime_state(&config.state_file, state) {
        state.verified_at = None;
        let reason = format!("{reason}; handback persistence unverified: {error:#}");
        state.last_reason = reason.clone();
        transition = match transition {
            Ok(_) => Err(anyhow!(reason)),
            Err(prior) => Err(prior.context(reason)),
        };
    }
    transition
}

pub(super) fn recover_if_needed(
    config: &Config,
    state: &mut RuntimeState,
    kind: Handback,
    reason: &str,
) -> Result<Vec<String>> {
    if state.recovery_required() {
        Ok(handback(config, state, kind, reason)?.registers)
    } else {
        Ok(vec![])
    }
}

pub(super) fn note_verified_trial(config: &Config, state: &mut RuntimeState) -> Result<()> {
    let now = boundary_now();
    if state.trial_checkpoint_at.is_some_and(|at| now > at) {
        let mut next = state.clone();
        next.trial_checkpoint_at = Some(now);
        persist(config, state, next)?;
    }
    Ok(())
}

async fn change(service: ServiceState, starting: bool) -> impl IntoResponse {
    tokio::task::spawn_blocking(move || {
        let mut state = service.runtime.lock().unwrap();
        let result = if starting {
            start(&service, &mut state)
        } else {
            require_admission(&service).and_then(|()| {
                handback(
                    &service.config,
                    &mut state,
                    Handback::Live,
                    "requested heating handback",
                )
            })
        };
        let mut body = serde_json::json!(StatusResponse::from(&*state));
        let status = match result {
            Ok(transition) => {
                body["ok"] = true.into();
                body["action"] = transition.action.into();
                body["summary"] = transition.summary.into();
                body["verified"] = serde_json::json!(transition.registers);
                if !starting {
                    body["restored"] = body["verified"].clone();
                }
                StatusCode::OK
            }
            Err(error) => {
                error!("{error:#}");
                body["ok"] = false.into();
                body["error"] = format!("{error:#}").into();
                StatusCode::SERVICE_UNAVAILABLE
            }
        };
        (status, Json(body))
    })
    .await
    .unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": "heating transition failed"})),
        )
    })
}

pub(super) async fn api_start(State(service): State<ServiceState>) -> impl IntoResponse {
    change(service, true).await
}

pub(super) async fn api_handback(State(service): State<ServiceState>) -> impl IntoResponse {
    change(service, false).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{ebus_script_with_hook, test_service_state, BASELINE_READS};
    use std::cell::Cell;

    type Exchange = (&'static str, &'static str);

    const FIXED_READS: [Exchange; 12] = [
        ("read -f -c 700 Z1DayTemp", "21"),
        ("read -f -c 700 Z1NightTemp", "19"),
        ("read -f -c 700 HwcOpMode", "auto"),
        ("read -f -c 700 HwcSFMode", "auto"),
        ("read -f -c 700 HwcTempDesired", "45"),
        ("read -f -c 700 HwcTimer_Monday", FIXED_DHW_TIMER),
        ("read -f -c 700 HwcTimer_Tuesday", FIXED_DHW_TIMER),
        ("read -f -c 700 HwcTimer_Wednesday", FIXED_DHW_TIMER),
        ("read -f -c 700 HwcTimer_Thursday", FIXED_DHW_TIMER),
        ("read -f -c 700 HwcTimer_Friday", FIXED_DHW_TIMER),
        ("read -f -c 700 HwcTimer_Saturday", FIXED_DHW_TIMER),
        ("read -f -c 700 HwcTimer_Sunday", FIXED_DHW_TIMER),
    ];

    const TRIAL_READS: [Exchange; 3] = [
        BASELINE_READS[0],
        ("read -f -c 700 Hc1MinFlowTempDesired", "19"),
        ("read -f -c 700 Z1OpMode", "night"),
    ];

    const PREFLIGHT: [Exchange; 5] = [
        ("read -f -c 700 DisplayedOutsideTemp", "5"),
        ("read -f -c 700 Hc1MaxFlowTempDesired", "45"),
        FIXED_READS[1],
        ("read -f -c hmu RunDataStatuscode", "Standby"),
        ("read -f -c hmu Status01", "32;28;-;-;-;off"),
    ];

    fn activation() -> Vec<Exchange> {
        [
            FIXED_READS.as_slice(),
            &BASELINE_READS,
            &PREFLIGHT,
            &[
                BASELINE_READS[0],
                BASELINE_READS[1],
                ("write -c 700 Hc1MinFlowTempDesired 19", "done"),
                TRIAL_READS[1],
                BASELINE_READS[2],
                ("write -c 700 Z1OpMode night", "done"),
                TRIAL_READS[2],
            ],
            &FIXED_READS,
            &TRIAL_READS,
        ]
        .concat()
    }

    fn physical_handback() -> [Exchange; 7] {
        [
            ("read -f -c 700 Hc1HeatCurve", "0.73"),
            ("write -c 700 Hc1HeatCurve 0.55", "done"),
            BASELINE_READS[0],
            TRIAL_READS[1],
            ("write -c 700 Hc1MinFlowTempDesired 20", "done"),
            BASELINE_READS[1],
            BASELINE_READS[2],
        ]
    }

    struct FakeLedger {
        period: Cell<Option<(PeriodMode, DateTime<Utc>)>>,
        last_cutoff: Cell<Option<DateTime<Utc>>>,
        fail_close: Cell<bool>,
        lose_open_ack: Cell<bool>,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl FakeLedger {
        fn new(mode: PeriodMode) -> Self {
            Self {
                period: Cell::new(Some((mode, boundary_now() - chrono::TimeDelta::hours(1)))),
                last_cutoff: Cell::new(None),
                fail_close: Cell::new(false),
                lose_open_ack: Cell::new(false),
                events: Arc::default(),
            }
        }

        fn service(
            &self,
            mode: Mode,
            script: Vec<Exchange>,
        ) -> (ServiceState, std::thread::JoinHandle<()>) {
            let events = self.events.clone();
            let (port, peer) = ebus_script_with_hook(script, move |cmd| {
                events.lock().unwrap().push(cmd.to_owned())
            });
            let mut service = test_service_state(mode);
            service.config.ebusd_port = port;
            (service, peer)
        }
    }

    impl Ledger for FakeLedger {
        fn close(&self, cutoff: Cutoff, keep_vaillant: bool) -> Result<Close> {
            self.events.lock().unwrap().push("close".into());
            ensure!(!self.fail_close.get(), "ledger offline");
            if let Some((mode, at)) = self.period.get() {
                if matches!(mode, PeriodMode::Vaillant) && keep_vaillant {
                    return Ok(Close::AlreadyVaillant(at));
                }
                self.last_cutoff
                    .set(Some(cutoff.for_open(mode.evidence().0, at)?));
                self.period.set(None);
            }
            Ok(Close::Closed)
        }

        fn open(&self, mode: PeriodMode, at: DateTime<Utc>) -> Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("open {}", mode.evidence().0));
            ensure!(self.period.get().is_none(), "must close first");
            self.period.set(Some((mode, at)));
            ensure!(!self.lose_open_ack.get(), "response lost after commit");
            Ok(())
        }
    }

    fn room() -> RoomSample {
        RoomSample {
            temperature: 20.5,
            time: Utc::now(),
        }
    }

    #[test]
    fn transient_timer_timeout_can_verify_but_mismatch_is_final() {
        let ledger = FakeLedger::new(PeriodMode::Vaillant);
        let reg = "HwcTimer_Monday";
        let read = "read -f -c 700 HwcTimer_Monday";
        let (service, peer) = ledger.service(
            Mode::Disabled,
            vec![
                (read, "ERR: read timeout"),
                (read, FIXED_DHW_TIMER),
                (read, "wrong timer"),
            ],
        );
        verify_text(
            &service.config,
            reg,
            FIXED_DHW_TIMER,
            Instant::now() + SAMPLE_MAX_AGE,
        )
        .unwrap();
        assert!(verify_text(
            &service.config,
            reg,
            FIXED_DHW_TIMER,
            Instant::now() + SAMPLE_MAX_AGE
        )
        .is_err());
        peer.join().unwrap();
    }

    #[test]
    fn heating_verification_retries_only_explicit_transients_once() {
        let curve = BASELINE_READS[0].0;
        let ledger = FakeLedger::new(PeriodMode::Vaillant);
        let (service, peer) = ledger.service(
            Mode::Disabled,
            vec![
                (curve, "ERR: arbitration lost"),
                BASELINE_READS[0],
                (curve, "ERR: SYN received"),
                (curve, "ERR: read timeout"),
                (curve, "ERR: unknown command"),
                (curve, "0.73"),
                BASELINE_READS[2],
            ],
        );
        let verify = || Setting::Curve(0.55).verify(&service.config, None);
        verify().unwrap();
        let err = format!("{:#}", verify().unwrap_err());
        assert!(err.contains("SYN received") && err.contains("read timeout"));
        assert!(format!("{:#}", verify().unwrap_err()).contains("unknown command"));
        assert!(format!("{:#}", verify().unwrap_err()).contains("expected 0.55"));
        Setting::Zone(ZoneMode::Auto)
            .verify(&service.config, None)
            .unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn uncertain_start_write_is_not_resent_and_both_failures_remain_visible() {
        let ledger = FakeLedger::new(PeriodMode::Vaillant);
        let mut script = activation();
        let i = script
            .iter()
            .position(|(cmd, _)| cmd.starts_with("write"))
            .unwrap();
        script.truncate(i + 1);
        script[i].1 = "ERR: read timeout";
        script.extend([
            (BASELINE_READS[0].0, "ERR: not found"),
            BASELINE_READS[1],
            BASELINE_READS[2],
        ]);
        let (service, peer) = ledger.service(Mode::Disabled, script);
        let mut state = service.runtime.lock().unwrap();
        let err = start_with(&service, &mut state, &ledger, room())
            .err()
            .unwrap();
        peer.join().unwrap();
        let saved = load_runtime_state(&service.config.state_file).unwrap();
        for text in [format!("{err:#}"), saved.last_reason] {
            assert!(
                text.contains(
                    "trial start failed: write Hc1MinFlowTempDesired=19: ERR: read timeout"
                ),
                "{text}"
            );
            assert!(
                text.contains("physical heating handback unverified")
                    && text.contains("read Hc1HeatCurve: ebusd: ERR: not found"),
                "{text}"
            );
        }
        assert!(saved.needs_handback && saved.verified_at.is_none());
        assert_eq!(saved.mode, Mode::Disabled);
        assert!(ledger.period.get().is_none());
        fs::remove_file(&service.config.state_file).unwrap();
    }

    #[test]
    fn transition_edges_surround_all_plant_mutations_and_are_idempotent() {
        let ledger = FakeLedger::new(PeriodMode::Vaillant);
        let mut script = activation();
        script.extend(physical_handback());
        script.extend(FIXED_READS);
        script.extend(BASELINE_READS);
        script.extend(FIXED_READS);
        script.extend(BASELINE_READS);
        let (service, peer) = ledger.service(Mode::Disabled, script);
        let config = &service.config;
        let mut state = service.runtime.lock().unwrap();

        start_with(&service, &mut state, &ledger, room()).unwrap();
        assert_eq!(state.mode, Mode::HeatingTrial);
        assert!(state.verified_at.is_some() && state.needs_handback);
        assert_eq!(start(&service, &mut state).unwrap().action, "unchanged");

        let result = handback_with(config, &mut state, &ledger, Handback::Live, "test").unwrap();
        assert_eq!(result.action, "handed_back");
        let period_at = state.verified_at.unwrap();
        let retry = handback_with(config, &mut state, &ledger, Handback::Live, "retry").unwrap();
        assert_eq!(retry.action, "unchanged");
        assert_eq!(state.verified_at, Some(period_at));
        assert!(!state.recovery_required());
        peer.join().unwrap();

        let events = ledger.events.lock().unwrap();
        let find = |text: &str| events.iter().position(|event| event == text).unwrap();
        let close_1 = find("close");
        let open_adaptive = find("open adaptive");
        let close_2 = events
            .iter()
            .enumerate()
            .skip(open_adaptive)
            .find(|(_, event)| *event == "close")
            .unwrap()
            .0;
        let open_vaillant = find("open vaillant");
        let writes: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| event.starts_with("write"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(writes.len(), 4);
        for i in writes {
            assert!((close_1 < i && i < open_adaptive) || (close_2 < i && i < open_vaillant));
        }
        for (close, open) in [(close_1, open_adaptive), (close_2, open_vaillant)] {
            assert!(events[close..open]
                .iter()
                .any(|event| event == "read -f -c 700 HwcTimer_Sunday"));
            assert_eq!(events[open - 1], "read -f -c 700 Z1OpMode");
        }
        fs::remove_file(&config.state_file).unwrap();
    }

    #[test]
    fn ledger_close_failure_refuses_start_without_writing_plant() {
        let ledger = FakeLedger::new(PeriodMode::Vaillant);
        ledger.fail_close.set(true);
        let (service, peer) = ledger.service(
            Mode::Disabled,
            [FIXED_READS.as_slice(), &BASELINE_READS, &PREFLIGHT].concat(),
        );
        let mut state = service.runtime.lock().unwrap();
        let err = start_with(&service, &mut state, &ledger, room())
            .err()
            .unwrap();
        assert!(err.to_string().contains("ledger offline"));
        peer.join().unwrap();
        assert!(state.pending_ledger_close.is_some());
        assert!(matches!(
            ledger.period.get(),
            Some((PeriodMode::Vaillant, _))
        ));
        assert!(ledger
            .events
            .lock()
            .unwrap()
            .iter()
            .all(|e| !e.starts_with("write")));
        fs::remove_file(&service.config.state_file).unwrap();
    }

    #[test]
    fn failed_adaptive_readbacks_or_ambiguous_open_restore_heating_without_opening_vaillant() {
        for lose_ack in [false, true] {
            let ledger = FakeLedger::new(PeriodMode::Vaillant);
            ledger.lose_open_ack.set(lose_ack);
            let mut script = activation();
            if !lose_ack {
                let verification = script.len() - FIXED_READS.len() - TRIAL_READS.len();
                script.truncate(verification + 4);
                // A manual boost is detected, never cancelled or reset.
                script[verification + 3].1 = "load";
            }
            script.extend([
                BASELINE_READS[0],
                TRIAL_READS[1],
                ("write -c 700 Hc1MinFlowTempDesired 20", "done"),
                BASELINE_READS[1],
                TRIAL_READS[2],
                ("write -c 700 Z1OpMode auto", "done"),
                BASELINE_READS[2],
            ]);
            let (service, peer) = ledger.service(Mode::Disabled, script);
            let mut state = service.runtime.lock().unwrap();
            let err = start_with(&service, &mut state, &ledger, room())
                .err()
                .unwrap();
            assert!(format!("{err:#}").contains("attribution unverified"));
            let saved = load_runtime_state(&service.config.state_file).unwrap();
            assert_eq!(saved.mode, Mode::Disabled);
            assert!(saved.verified_at.is_none() && !saved.recovery_required());
            assert!(ledger.period.get().is_none());
            peer.join().unwrap();
            let events = ledger.events.lock().unwrap();
            assert!(!events
                .iter()
                .any(|e| e == "open vaillant" || e.starts_with("write -c 700 Hwc")));
            fs::remove_file(&service.config.state_file).unwrap();
        }
    }

    #[test]
    fn unavailable_ledger_never_prevents_physical_handback_and_retry_uses_original_boundary() {
        let ledger = FakeLedger::new(PeriodMode::Adaptive);
        ledger.fail_close.set(true);
        let mut script = physical_handback().to_vec();
        script.extend(BASELINE_READS);
        script.extend(FIXED_READS);
        script.extend(BASELINE_READS);
        let (service, peer) = ledger.service(Mode::HeatingTrial, script);
        let mut state = service.runtime.lock().unwrap();
        let config = &service.config;

        let err = handback_with(config, &mut state, &ledger, Handback::Live, "test")
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("returned to Vaillant; pilot ledger unverified"));
        let mut restart = load_runtime_state(&config.state_file).unwrap();
        assert_eq!(restart.mode, Mode::Disabled);
        assert!(!restart.needs_handback && restart.verified_at.is_none());
        let original = restart.pending_ledger_close.unwrap().requested_at;
        assert!(matches!(
            ledger.period.get(),
            Some((PeriodMode::Adaptive, _))
        ));

        ledger.fail_close.set(false);
        handback_with(
            config,
            &mut restart,
            &ledger,
            Handback::Recovery,
            "startup recovery",
        )
        .unwrap();
        assert_eq!(ledger.last_cutoff.get(), Some(original));
        assert!(matches!(
            ledger.period.get(),
            Some((PeriodMode::Vaillant, _))
        ));
        assert!(!restart.recovery_required());
        peer.join().unwrap();
        fs::remove_file(&config.state_file).unwrap();
    }

    #[test]
    fn crash_recovery_ends_at_last_durable_verification_not_restart_time() {
        let ledger = FakeLedger::new(PeriodMode::Adaptive);
        let (service, peer) = ledger.service(
            Mode::HeatingTrial,
            [
                physical_handback().as_slice(),
                &FIXED_READS,
                &BASELINE_READS,
            ]
            .concat(),
        );
        let mut state = service.runtime.lock().unwrap();
        let checkpoint = boundary_now() - chrono::TimeDelta::minutes(5);
        state.trial_checkpoint_at = Some(checkpoint);
        handback_with(
            &service.config,
            &mut state,
            &ledger,
            Handback::Recovery,
            "crash",
        )
        .unwrap();
        assert_eq!(ledger.last_cutoff.get(), Some(checkpoint));
        assert!(!state.mode.is_active());
        peer.join().unwrap();
        fs::remove_file(&service.config.state_file).unwrap();
    }

    #[test]
    fn invalid_handback_readback_leaves_gap_and_recovery_marker() {
        let ledger = FakeLedger::new(PeriodMode::Adaptive);
        let script = [
            BASELINE_READS[0],
            BASELINE_READS[1],
            TRIAL_READS[2],
            ("write -c 700 Z1OpMode auto", "done"),
            TRIAL_READS[2],
        ];
        let (service, peer) = ledger.service(Mode::HeatingTrial, script.into());
        let mut state = service.runtime.lock().unwrap();
        let err = handback_with(&service.config, &mut state, &ledger, Handback::Live, "test")
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("physical heating handback unverified"));
        let saved = load_runtime_state(&service.config.state_file).unwrap();
        assert!(saved.needs_handback && saved.verified_at.is_none());
        assert!(ledger.period.get().is_none());
        assert_eq!(saved.mode, Mode::Disabled);
        peer.join().unwrap();
        fs::remove_file(&service.config.state_file).unwrap();
    }

    #[test]
    fn cutoff_cannot_claim_unconfirmed_adaptive_time_or_close_a_newer_period() {
        let now = boundary_now();
        let start = now - chrono::TimeDelta::minutes(2);
        let cutoff = Cutoff {
            requested_at: now,
            adaptive_until: Some(start),
        };
        assert_eq!(
            cutoff.for_open("adaptive", start).unwrap(),
            start + chrono::TimeDelta::microseconds(1)
        );
        assert!(cutoff
            .for_open("vaillant", now + chrono::TimeDelta::seconds(1))
            .is_err());
    }
}
