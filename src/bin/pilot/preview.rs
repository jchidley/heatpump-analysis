//! Counterfactual occupied heating, evaluated with no actuator or runtime writes.
use super::*;
use chrono::{Datelike, Days, Weekday};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::LazyLock;

pub(super) async fn handle(State(service): State<ServiceState>) -> impl IntoResponse {
    match tokio::task::spawn_blocking(move || {
        // A disconnected HTTP client must not release admission while its reads
        // or append are still running.
        static IN_FLIGHT: Mutex<()> = Mutex::new(());
        let _request = IN_FLIGHT.try_lock().map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "A heating preview is already running.".to_owned(),
            )
        })?;
        let preview = collect(&service).map_err(|err| {
            error!("heating preview failed: {err:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not collect a heating preview.".to_owned(),
            )
        })?;
        append(&service.config, &preview).map_err(|err| {
            error!("heating preview persistence failed: {err:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Preview not confirmed saved: {err:#}"),
            )
        })?;
        Ok::<_, (StatusCode, String)>(preview)
    })
    .await
    {
        Ok(Ok(preview)) => Json(preview).into_response(),
        Ok(Err((status, summary))) => failure(status, summary),
        Err(err) => {
            error!("heating preview worker failed: {err}");
            failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Heating preview worker failed.".to_owned(),
            )
        }
    }
}

fn failure(status: StatusCode, summary: String) -> axum::response::Response {
    (
        status,
        Json(serde_json::json!({"ok": false, "error": summary, "summary": summary})),
    )
        .into_response()
}

#[derive(Serialize)]
struct Preview {
    ok: bool,
    summary: String,
    kind: &'static str,
    ts: DateTime<Utc>,
    preview_mode: Mode,
    coast_enabled: bool,
    observed: Observed,
    outer: Outer,
    feedback: Feedback,
    dhw: DhwObservation,
}

#[derive(Serialize)]
struct Observed {
    runtime: StatusResponse,
    runtime_sampled_at: DateTime<Utc>,
    zone_mode: Option<String>,
    current_curve: Option<f64>,
    actual_flow_desired_c: Option<f64>,
    actual_flow_c: Option<f64>,
    return_c: Option<f64>,
    outside_c: Option<f64>,
    run_status: Option<String>,
    ebus_sample_started_at: DateTime<Utc>,
    ebus_sample_age_ms: u128,
    ebus_sample_fresh: bool,
    leather_c: Option<f64>,
    leather_sampled_at: Option<DateTime<Utc>>,
    leather_fresh: bool,
}

#[derive(Debug, Serialize)]
struct Outer {
    action: &'static str,
    reason: String,
    target_leather_c: f64,
    proposed_curve: Option<f64>,
    feedback_target_flow_c: Option<f64>,
    model: Option<OuterModel>,
}

#[derive(Debug, Serialize)]
struct OuterModel {
    forecast: Option<ForecastHour>,
    live_delta_t_c: Option<f64>,
    required_mwt_c: Option<f64>,
    required_flow_c: Option<f64>,
    seed_curve: Option<f64>,
    suppress_inner_flow_chase: bool,
}

#[derive(Debug, Serialize)]
struct Feedback {
    action: &'static str,
    reason: &'static str,
    target_source: &'static str,
    target_flow_c: Option<f64>,
    error_c: Option<f64>,
    proposed_curve: Option<f64>,
    observed_zone_matches_trial: bool,
}

fn collect(service: &ServiceState) -> Result<Preview> {
    static FORECAST: LazyLock<Arc<Mutex<Option<ForecastCache>>>> =
        LazyLock::new(|| Arc::new(Mutex::new(None)));
    let config = &service.config;
    let leather = control_room_sample(config);
    let forecast = if leather.is_ok() {
        Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .ok()
            .and_then(|client| {
                get_forecast_for_hour(&client, config, &FORECAST, Local::now().naive_local())
            })
    } else {
        None
    };

    let dhw = read_dhw(config);
    let runtime = StatusResponse::from(
        &*service
            .runtime
            .lock()
            .map_err(|_| anyhow!("controller runtime is unavailable"))?,
    );
    let runtime_sampled_at = Utc::now();
    let sample_started = Instant::now();
    let sample_started_at = Utc::now();
    let zone_mode = ebusd_read(config, "700", "Z1OpMode")
        .ok()
        .filter(|mode| matches!(mode.as_str(), "auto" | "day" | "night" | "off"));
    let sample = HeatingSample::read(config);

    let now = Local::now();
    let forecast = forecast.filter(|hour| hour.time == now.format("%Y-%m-%dT%H:00").to_string());
    let mut outer = outer(
        config,
        &sample,
        leather.as_ref().map_err(|err| format!("{err:#}")).copied(),
        forecast,
        now,
    );
    let ts = Utc::now();
    let leather_fresh = leather
        .as_ref()
        .is_ok_and(|room| room.remaining(ts).is_some());
    let ebus_age = sample_started.elapsed();
    let hold = if service.stopping.load(Ordering::Acquire) {
        Some("controller is stopping")
    } else if runtime.handback_pending {
        Some("controller handback is unverified")
    } else if zone_mode.is_none() {
        Some("zone mode unavailable or invalid")
    } else if ebus_age >= SAMPLE_MAX_AGE {
        Some("eBUS sample expired")
    } else if outer.model.is_some() && !leather_fresh {
        Some("Leather sample expired during calculation")
    } else {
        None
    };
    if let Some(reason) = hold {
        outer.action = "hold_unverified";
        outer.reason = reason.into();
        outer.proposed_curve = None;
        outer.feedback_target_flow_c = None;
    }

    let feedback = feedback(config, &sample, zone_mode.as_deref(), &outer);
    let (dhw_active, defrost_active) = busy_status(sample.status.as_deref());
    let dhw_summary = if let Some(slot) = &dhw.current_opportunity {
        format!("DHW timer window open until {}.", slot.end)
    } else if let Some(slot) = &dhw.next_opportunity {
        format!(
            "Next DHW timer window: {} {}–{}.",
            slot.local_date, slot.start, slot.end
        )
    } else {
        "No DHW timer opportunity verified.".into()
    };
    let summary = format!(
        "Preview only (no changes). Outer: {}. 1-minute feedback: {}. {} {dhw_summary}",
        outer.proposed_curve.map_or_else(
            || outer.reason.clone(),
            |curve| format!(
                "curve {:.2} → {curve:.2}, {}",
                sample.curve.unwrap(),
                outer.reason
            ),
        ),
        feedback.proposed_curve.map_or_else(
            || feedback.reason.into(),
            |curve| format!("curve {:.2} → {curve:.2}", sample.curve.unwrap()),
        ),
        if feedback.observed_zone_matches_trial {
            "VRC zone is in trial night mode."
        } else {
            "VRC is not verified in trial night mode; any estimate uses the current readback."
        }
    );

    Ok(Preview {
        ok: true,
        summary,
        kind: "heating_preview",
        ts,
        preview_mode: Mode::HeatingTrial,
        coast_enabled: false,
        observed: Observed {
            runtime,
            runtime_sampled_at,
            zone_mode,
            current_curve: sample.curve,
            actual_flow_desired_c: sample.flow_desired,
            actual_flow_c: sample.flow_actual,
            return_c: sample.return_actual,
            outside_c: sample.outside,
            run_status: sample.status,
            ebus_sample_started_at: sample_started_at,
            ebus_sample_age_ms: ebus_age.as_millis(),
            ebus_sample_fresh: ebus_age < SAMPLE_MAX_AGE,
            leather_c: leather.as_ref().ok().map(|room| room.temperature),
            leather_sampled_at: leather.ok().map(|room| room.time),
            leather_fresh,
        },
        outer,
        feedback,
        dhw: DhwObservation {
            dhw_active,
            defrost_active,
            ..dhw
        },
    })
}

fn busy_status(status: Option<&str>) -> (Option<bool>, Option<bool>) {
    let Some(status) = status else {
        return (None, None);
    };
    let name = status.to_ascii_lowercase();
    let dhw = name.contains("warm_water");
    let defrost = name.contains("defrost");
    if dhw || defrost || heating_status(Some(status)) {
        (Some(dhw), Some(defrost))
    } else {
        (None, None)
    }
}

fn outer(
    config: &Config,
    sample: &HeatingSample,
    leather: std::result::Result<RoomSample, String>,
    forecast: Option<ForecastHour>,
    now: DateTime<Local>,
) -> Outer {
    let target_leather_c = overnight_target_leather(&config.model, now.time());
    let mut result = Outer {
        action: "hold_unverified",
        reason: String::new(),
        target_leather_c,
        proposed_curve: None,
        feedback_target_flow_c: None,
        model: None,
    };
    let (dhw, defrost) = busy_status(sample.status.as_deref());
    if dhw == Some(true) || defrost == Some(true) {
        result.action = "hold_busy";
        result.reason = if dhw == Some(true) {
            "DHW in progress"
        } else {
            "defrost in progress"
        }
        .into();
        return result;
    }

    let inputs = (|| {
        ensure!(
            sample.started.elapsed() < SAMPLE_MAX_AGE,
            "eBUS sample expired"
        );
        ensure!(
            heating_status(sample.status.as_deref()),
            "heat-pump operating state missing or unverified"
        );
        let outside = sample
            .outside
            .context("outdoor temperature missing or invalid")?;
        ensure!(outside <= 17.0, "above the 17°C adaptive heating limit");
        let curve = sample.curve.context("heating curve missing or invalid")?;
        let demand = sample
            .flow_desired
            .filter(|v| (0.0..=45.0).contains(v))
            .context("VRC flow demand missing or invalid")?;
        let room = leather.map_err(|err| anyhow!("Leather temperature unavailable: {err}"))?;
        ensure!(
            room.remaining(now.with_timezone(&Utc)).is_some(),
            "Leather sample expired"
        );
        Ok((outside, curve, demand))
    })();
    let (outside, curve, demand) = match inputs {
        Ok(inputs) => inputs,
        Err(err) => {
            result.reason = err.to_string();
            return result;
        }
    };
    // Same ΔT refinement as the live outer cycle; never use DHW/standby ΔT.
    let live_dt = match (
        sample.status.as_deref(),
        sample.flow_actual,
        sample.return_actual,
    ) {
        (Some("Heating_Compressor_active"), Some(flow), Some(ret))
            if (1.0..=12.0).contains(&(flow - ret)) =>
        {
            Some(flow - ret)
        }
        _ => None,
    };
    let calc = calculate_required_curve_for_target(
        config,
        target_leather_c,
        outside,
        live_dt,
        forecast.as_ref(),
    );
    result.model = Some(OuterModel {
        forecast,
        live_delta_t_c: live_dt,
        required_mwt_c: calc.required_mwt,
        required_flow_c: calc.required_flow,
        seed_curve: calc.required_curve,
        suppress_inner_flow_chase: calc.suppress_inner_flow_chase,
    });
    let (Some(flow), Some(seed)) = (
        calc.required_flow.filter(|v| valid_target_flow(*v)),
        calc.required_curve.filter(|v| valid_curve(*v)),
    ) else {
        result.reason = "model did not supply a safe flow and curve".into();
        return result;
    };
    result.feedback_target_flow_c = (!calc.suppress_inner_flow_chase).then_some(flow);
    result.action = "hold";
    if (seed - curve).abs() <= config.model.curve_deadband {
        result.reason = format!("within curve deadband; {}", calc.reason);
    } else if should_defer_outer_curve_reset(
        curve,
        seed,
        flow,
        Some(demand),
        config.model.inner_loop_deadband_c,
    ) {
        result.reason = format!(
            "downward reset deferred while VRC flow demand lags; {}",
            calc.reason
        );
    } else {
        result.action = "adjust_curve";
        result.reason = calc.reason;
        result.proposed_curve = Some(seed);
    }
    result
}

/// Compute one independent tick using the observed curve and demand, not the
/// proposed outer seed (no such seed has been applied to the controller).
fn feedback(
    config: &Config,
    sample: &HeatingSample,
    zone: Option<&str>,
    outer: &Outer,
) -> Feedback {
    let mut result = Feedback {
        action: "hold",
        reason: "no safe outer feedback target",
        target_source: "preview_outer",
        target_flow_c: outer.feedback_target_flow_c,
        error_c: None,
        proposed_curve: None,
        observed_zone_matches_trial: zone == Some("night"),
    };
    let Some(target) = result.target_flow_c else {
        if outer
            .model
            .as_ref()
            .is_some_and(|m| m.suppress_inner_flow_chase)
            && outer.action != "hold_unverified"
        {
            result.reason = "warm low-load fallback suppresses flow chasing";
        }
        return result;
    };
    let (Some(demand), Some(curve)) = (sample.flow_desired, sample.curve) else {
        result.reason = "observed VRC flow demand or curve unavailable";
        return result;
    };
    (result.reason, result.error_c, result.proposed_curve) =
        feedback_step(&config.model, target, demand, curve);
    if result.proposed_curve.is_some() {
        result.action = "adjust_curve";
    }
    result
}

fn feedback_step(
    model: &ModelConfig,
    target: f64,
    demand: f64,
    curve: f64,
) -> (&'static str, Option<f64>, Option<f64>) {
    if demand < 1.0 {
        return ("no VRC flow demand", None, None);
    }
    let error = target - demand;
    let (gain, deadband) = if curve < 0.25 {
        (
            model.inner_loop_gain * 0.5,
            model.inner_loop_deadband_c * 2.0,
        )
    } else {
        (model.inner_loop_gain, model.inner_loop_deadband_c)
    };
    if error.abs() <= deadband {
        return ("within feedback deadband", Some(error), None);
    }
    let step = (gain * error).clamp(-model.inner_loop_max_step, model.inner_loop_max_step);
    let proposed = round2(clamp_curve(curve + step));
    if (proposed - curve).abs() < 0.005 {
        return (
            "curve would not change after clamping and rounding",
            Some(error),
            None,
        );
    }
    ("proportional feedback step", Some(error), Some(proposed))
}

#[derive(Serialize)]
struct DhwObservation {
    read_started_at: DateTime<Utc>,
    mode: Option<String>,
    current_opportunity: Option<Opportunity>,
    next_opportunity: Option<Opportunity>,
    schedule_note: String,
    dhw_active: Option<bool>,
    defrost_active: Option<bool>,
}

#[derive(Debug, Serialize)]
struct Opportunity {
    local_date: chrono::NaiveDate,
    start: String,
    end: String,
}

fn read_dhw(config: &Config) -> DhwObservation {
    let now = Local::now();
    let mut observation = DhwObservation {
        read_started_at: now.with_timezone(&Utc),
        mode: ebusd_read(config, "700", "HwcOpMode").ok(),
        current_opportunity: None,
        next_opportunity: None,
        schedule_note: "observed fixed VRC timer; an opportunity is not a charge prediction".into(),
        dhw_active: None,
        defrost_active: None,
    };
    if observation.mode.as_deref() != Some("auto") {
        observation.schedule_note = "fixed DHW timer not verified in auto mode".into();
        return observation;
    }
    let today = now.date_naive();
    let windows = |day: chrono::NaiveDate| -> Result<Vec<Opportunity>> {
        let register = match day.weekday() {
            Weekday::Mon => "HwcTimer_Monday",
            Weekday::Tue => "HwcTimer_Tuesday",
            Weekday::Wed => "HwcTimer_Wednesday",
            Weekday::Thu => "HwcTimer_Thursday",
            Weekday::Fri => "HwcTimer_Friday",
            Weekday::Sat => "HwcTimer_Saturday",
            Weekday::Sun => "HwcTimer_Sunday",
        };
        let raw =
            ebusd_read(config, "700", register).with_context(|| format!("read {register}"))?;
        parse_timer(day, &raw).with_context(|| format!("parse {register}"))
    };
    match windows(today) {
        Ok(slots) => {
            let minute = now.format("%H:%M").to_string();
            for slot in slots {
                if slot.start > minute {
                    observation.next_opportunity = Some(slot);
                    break;
                }
                if slot.end > minute {
                    observation.current_opportunity = Some(slot);
                }
            }
            if observation.next_opportunity.is_none() {
                match windows(today.checked_add_days(Days::new(1)).unwrap()) {
                    Ok(slots) => observation.next_opportunity = slots.into_iter().next(),
                    Err(err) => {
                        observation.schedule_note = format!("next DHW opportunity unknown: {err:#}")
                    }
                }
            }
        }
        Err(err) => {
            observation.schedule_note = format!("fixed DHW opportunities unavailable: {err:#}")
        }
    }
    observation
}

fn parse_timer(date: chrono::NaiveDate, raw: &str) -> Result<Vec<Opportunity>> {
    let raw: Vec<_> = raw.split(';').map(str::trim).collect();
    ensure!(raw.len() == 6, "expected three timer pairs");
    let mut slots: Vec<Opportunity> = Vec::new();
    let normalize = |value| -> Result<String> {
        Ok(parse_time(value)
            .context("invalid timer time")?
            .format("%H:%M")
            .to_string())
    };
    for pair in raw.chunks_exact(2) {
        if pair == ["-:-", "-:-"] {
            continue;
        }
        let start = normalize(pair[0])?;
        // In VRC timer readback -:- is end-of-day when paired with a start.
        let end = if pair[1] == "-:-" {
            "24:00".to_owned()
        } else {
            normalize(pair[1])?
        };
        ensure!(start < end, "invalid timer pair");
        ensure!(
            slots.last().is_none_or(|prev| prev.end <= start),
            "overlapping or unsorted timer pairs"
        );
        slots.push(Opportunity {
            local_date: date,
            start,
            end,
        });
    }
    Ok(slots)
}

fn append(config: &Config, preview: &Preview) -> Result<()> {
    let path = config
        .jsonl_log_file
        .with_file_name("heating-preview.jsonl");
    append_line(&path, [&config.state_file, &config.jsonl_log_file], preview)
        .with_context(|| format!("append and sync {}", path.display()))
}

fn append_line(path: &Path, protected: [&Path; 2], record: &impl Serialize) -> Result<()> {
    ensure!(
        !protected.contains(&path),
        "preview path conflicts with a controller file"
    );
    ensure_parent(path)?;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(meta.is_file(), "preview path is not a regular file"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
        Err(err) => return Err(err).context("inspect preview path"),
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "preview path is not a regular file");
    for other in protected {
        match fs::metadata(other) {
            Ok(other) => ensure!(
                (meta.dev(), meta.ino()) != (other.dev(), other.ino()),
                "preview path aliases a controller file"
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
            Err(err) => return Err(err).context("check for a controller file alias"),
        }
    }
    file.write_all(&line)?;
    file.sync_all()?;
    File::open(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sample(status: &'static str) -> HeatingSample {
        HeatingSample {
            status: Some(status.into()),
            outside: Some(5.0),
            flow_desired: Some(25.0),
            flow_actual: Some(30.0),
            return_actual: Some(26.0),
            curve: Some(0.55),
            started: Instant::now(),
        }
    }

    #[test]
    fn shadow_outer_never_coasts_and_feedback_uses_observed_curve() {
        let config = default_config();
        // Deliberately within the old coast condition: mild, high Leather,
        // past waking hours and far from pre-heat.
        let now = Local
            .with_ymd_and_hms(2026, 1, 15, 1, 0, 0)
            .single()
            .unwrap();
        let room = RoomSample {
            time: now.with_timezone(&Utc),
            temperature: 21.0,
        };
        let sample = sample("Heating_Compressor_active");
        let outer = outer(&config, &sample, Ok(room), None, now);
        assert_eq!(outer.target_leather_c, 20.0);
        assert!(matches!(outer.action, "hold" | "adjust_curve"));
        let model = outer.model.as_ref().unwrap();
        assert_eq!(model.live_delta_t_c, Some(4.0));
        assert!(outer.feedback_target_flow_c.is_some());
        let tick = feedback(&config, &sample, Some("auto"), &outer);
        assert!(!tick.observed_zone_matches_trial);
        assert_eq!(tick.target_source, "preview_outer");
        assert_eq!(tick.target_flow_c, outer.feedback_target_flow_c);
        assert_eq!(
            tick.proposed_curve,
            feedback_step(&config.model, tick.target_flow_c.unwrap(), 25.0, 0.55).2
        );
    }

    #[test]
    fn busy_unverified_and_expired_inputs_block_both_proposals() {
        let config = default_config();
        let now = Local::now();
        let room = RoomSample {
            time: now.with_timezone(&Utc),
            temperature: 20.0,
        };
        for (status, expected) in [
            ("Warm_Water_pump_active", "hold_busy"),
            ("Defrost_active", "hold_busy"),
            ("unknown", "hold_unverified"),
        ] {
            let sample = sample(status);
            let outer = outer(&config, &sample, Ok(room), None, now);
            assert_eq!(outer.action, expected);
            assert!(outer.proposed_curve.is_none());
            assert!(feedback(&config, &sample, Some("night"), &outer)
                .proposed_curve
                .is_none());
        }
        let heating = sample("Heating_Compressor_active");
        let old_room = RoomSample {
            time: room.time - chrono::TimeDelta::from_std(ROOM_MAX_AGE).unwrap(),
            ..room
        };
        let hold = outer(&config, &heating, Ok(old_room), None, now);
        assert_eq!(hold.reason, "Leather sample expired");
        let old_ebus = HeatingSample {
            started: Instant::now() - SAMPLE_MAX_AGE,
            ..heating
        };
        let hold = outer(&config, &old_ebus, Ok(room), None, now);
        assert_eq!(hold.reason, "eBUS sample expired");
    }

    #[test]
    fn feedback_keeps_no_demand_floor_and_step_caps() {
        let model = ModelConfig {
            inner_loop_gain: 0.05,
            ..ModelConfig::default()
        };
        assert_eq!(feedback_step(&model, 34.0, 0.0, 0.55).2, None);
        assert_eq!(feedback_step(&model, 30.0, 29.2, 0.24).2, None);
        assert_eq!(feedback_step(&model, 30.0, 29.2, 0.25).2, Some(0.29));
        assert_eq!(feedback_step(&model, 30.0, 20.0, 0.55).2, Some(0.75));
        assert_eq!(feedback_step(&model, 25.0, 35.0, CURVE_FLOOR).2, None);
        assert_eq!(feedback_step(&model, 34.0, 30.0, CURVE_CEILING).2, None);
    }

    #[test]
    fn timer_pairs_preserve_end_of_day_and_reject_raw_midnight() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        let slots = parse_timer(day, "04:00;07:00;13:00;16:00;22:00;-:-").unwrap();
        assert_eq!(slots.len(), 3);
        assert_eq!((&*slots[2].start, &*slots[2].end), ("22:00", "24:00"));
        assert_eq!(slots[2].local_date, day);
        assert!(parse_timer(day, "-:-;-:-;-:-;-:-;-:-;-:-")
            .unwrap()
            .is_empty());
        assert!(parse_timer(day, "04:00;07:00;13:00;16:00;22:00;00:00").is_err());
        assert!(parse_timer(day, "04:00;07:00;06:00;16:00;-:-;-:-").is_err());
    }

    #[tokio::test]
    async fn handler_only_reads_ebus_and_appends_the_returned_preview() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let finished = Arc::new(AtomicBool::new(false));
        let peer_finished = Arc::clone(&finished);
        let fake = std::thread::spawn(move || {
            let mut reads = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if peer_finished.load(Ordering::Acquire) {
                            return reads;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(err) => panic!("{err}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut command = String::new();
                stream.read_to_string(&mut command).unwrap();
                assert!(command.starts_with("read -f -c "), "{command}");
                let reg = command.split_whitespace().last().unwrap();
                let reply = match reg {
                    "HwcOpMode" => "auto",
                    reg if reg.starts_with("HwcTimer_") => "04:00;07:00;13:00;16:00;22:00;-:-",
                    "Z1OpMode" => "auto",
                    "DisplayedOutsideTemp" => "5.0",
                    "Hc1ActualFlowTempDesired" => "30.0",
                    "RunDataFlowTemp" => "33.0",
                    "RunDataReturnTemp" => "29.0",
                    "Hc1HeatCurve" => "0.55",
                    "RunDataStatuscode" => "Heating_Compressor_active",
                    "Status01" => "1;2;3;4;5;hwc",
                    _ => panic!("unexpected read: {command}"),
                };
                stream.write_all(reply.as_bytes()).unwrap();
                reads.push(reg.to_owned());
            }
            panic!("test did not finish");
        });

        let dir = std::env::temp_dir().join(format!(
            "preview-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let mut config = default_config();
        config.ebusd_port = port;
        // Avoid external DB and forecast access; busy DHW still takes priority.
        config.topics.leather_temp = "unsupported/topic".into();
        config.state_file = dir.join("state.toml");
        config.jsonl_log_file = dir.join("actions.jsonl");
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let service = ServiceState {
            config,
            runtime: Arc::clone(&runtime),
            stopping: Arc::new(AtomicBool::new(false)),
            ready_at: Instant::now() + Duration::from_secs(120),
        };
        let response = handle(State(service.clone())).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["coast_enabled"], false);
        assert_eq!(payload["observed"]["runtime"]["mode"], "disabled");
        assert_eq!(payload["observed"]["ebus_sample_fresh"], true);
        assert_eq!(payload["outer"]["action"], "hold_busy");
        assert_eq!(payload["dhw"]["dhw_active"], true);
        assert!(payload["dhw"]["next_opportunity"]["start"].is_string());
        assert!(payload["feedback"]["proposed_curve"].is_null());
        let log = fs::read_to_string(dir.join("heating-preview.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&log).unwrap(),
            payload
        );
        assert_eq!(runtime.lock().unwrap().mode, Mode::Disabled);
        assert!(runtime.lock().unwrap().target_flow_c.is_none());
        assert!(!dir.join("state.toml").exists());
        assert!(!dir.join("actions.jsonl").exists());
        let alias = dir.join("actions.jsonl");
        fs::write(&alias, "action\n").unwrap();
        let preview_path = dir.join("heating-preview.jsonl");
        fs::remove_file(&preview_path).unwrap();
        fs::hard_link(&alias, &preview_path).unwrap();
        let response = handle(State(service)).await.into_response();
        finished.store(true, Ordering::Release);
        let reads = fake.join().unwrap();
        assert!(reads.iter().any(|reg| reg.starts_with("HwcTimer_")));
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["ok"], false);
        assert!(payload["error"]
            .as_str()
            .unwrap()
            .contains("aliases a controller file"));
        assert_eq!(fs::read_to_string(&alias).unwrap(), "action\n");
        fs::remove_dir_all(dir).unwrap();
    }
}
