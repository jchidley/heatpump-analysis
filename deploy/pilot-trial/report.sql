BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL TIME ZONE 'UTC';
SET LOCAL jit=off;
SET LOCAL statement_timeout='60s';
SELECT COALESCE(NULLIF(:'from', '')::timestamptz, '-infinity') AS report_from,
       least(NULLIF(:'until', '')::timestamptz, transaction_timestamp()) AS report_until
\gset
SELECT :'report_from'::timestamptz < :'report_until'::timestamptz AS valid_range
\gset
\if :valid_range
\else
DO $$ BEGIN RAISE EXCEPTION 'Report FROM must precede UNTIL and now'; END $$;
\endif

\echo 'Recorded attribution windows ([from, until); null end = open). Unverified time is never scored.'
SELECT from_at, until_at, mode, carryover_until, start_evidence, end_evidence
FROM pilot_trial.timeline
WHERE from_at < :'report_until'::timestamptz
  AND (until_at IS NULL OR until_at > :'report_from'::timestamptz)
ORDER BY from_at;

\echo 'Period comparison (UTC). MID kWh is partial observed whole-heat-pump electricity, including DHW.'
\echo 'Minutes are sampled slots, not uptime. DHW-flow minutes are a proxy, not run duration.'
WITH clipped AS (
    SELECT period_start, mode, phase, greatest(from_at, :'report_from'::timestamptz) AS from_at,
           least(until_at, :'report_until'::timestamptz) AS until_at
    FROM pilot_trial.comparison_windows
), windows AS (
    SELECT * FROM clipped WHERE from_at < until_at
)
SELECT w.period_start, w.mode, w.phase, w.from_at, w.until_at,
       round(extract(epoch FROM w.until_at - w.from_at) / 3600, 2) AS hours,
       round(meter.kwh, 3) AS observed_mid_kwh,
       round(100 * COALESCE(meter.seconds, 0) / extract(epoch FROM w.until_at - w.from_at), 1)
           AS mid_coverage_pct,
       meter.counter_drops,
       samples.minute_slots,
       samples.outside_samples AS outside_sampled_min,
       samples.outside_mean_c,
       samples.flow_samples AS dhw_flow_sampled_min,
       samples.dhw_minutes AS dhw_flow_positive_min,
       samples.aldora_samples AS aldora_sampled_min,
       samples.aldora_mean_c,
       decisions.decision_rows,
       decisions.last_decision_at,
       decisions.max_silence_min,
       CASE WHEN w.mode = 'adaptive' AND decisions.decision_rows = 0 THEN 'no adaptive rows'
            WHEN w.mode = 'vaillant' AND decisions.decision_rows > 0 THEN 'decision logs expected; check observed mode'
            ELSE 'see timestamps and coverage' END AS controller_evidence,
       feedback.cold_reports, feedback.hot_reports, feedback.ok_reports
FROM windows w
CROSS JOIN LATERAL (
    -- Deltas never cross report/phase/verified boundaries. No interpolation,
    -- reset repair or attribution of long-gap consumption to a specific mode.
    WITH readings AS (
        SELECT time, CASE WHEN "electric_Energy" >= 0 AND "electric_Energy" < 'Infinity'
                          THEN "electric_Energy"::numeric END AS kwh
        FROM public.heatpump
        WHERE time >= w.from_at AND time < w.until_at AND "electric_Energy" IS NOT NULL
    ), pairs AS (
        SELECT kwh - lag(kwh) OVER (ORDER BY time) AS delta,
               extract(epoch FROM time - lag(time) OVER (ORDER BY time)) AS seconds
        FROM readings
    )
    SELECT sum(delta) FILTER (WHERE delta >= 0 AND seconds BETWEEN 0.000001 AND 60) AS kwh,
           sum(seconds) FILTER (WHERE delta >= 0 AND seconds BETWEEN 0.000001 AND 60) AS seconds,
           CASE WHEN count(delta) > 0 THEN count(*) FILTER (WHERE delta < 0) END AS counter_drops
    FROM pairs
) meter
CROSS JOIN LATERAL (
    WITH ebus AS (
        SELECT date_trunc('minute', time) AS slot,
               avg(value) FILTER (WHERE field = 'OutsideTemp' AND value BETWEEN -50 AND 60 AND (value=0 OR abs(value) >= 1.17549435e-38))
                   AS outside_c,
               bool_or(value > 900) FILTER
                   (WHERE field = 'BuildingCircuitFlow' AND value BETWEEN 0 AND 3000) AS dhw
        FROM public.ebusd_poll
        WHERE time >= w.from_at AND time < w.until_at
          AND field IN ('OutsideTemp', 'BuildingCircuitFlow')
        GROUP BY 1
    ), aldora AS (
        SELECT date_trunc('minute', time) AS slot, avg(temperature) AS temperature
        FROM public.zigbee
        WHERE time >= w.from_at AND time < w.until_at AND device = 'aldora_temp_humid'
          AND temperature BETWEEN 0 AND 50
        GROUP BY 1
    )
    SELECT count(*) AS minute_slots,
           count(outside_c) AS outside_samples, round(avg(outside_c)::numeric, 2) AS outside_mean_c,
           count(dhw) AS flow_samples,
           CASE WHEN count(dhw) > 0 THEN count(*) FILTER (WHERE dhw) END AS dhw_minutes,
           count(temperature) AS aldora_samples,
           round(avg(temperature)::numeric, 2) AS aldora_mean_c
    FROM generate_series(date_trunc('minute', w.from_at),
                         date_trunc('minute', w.until_at - interval '1 microsecond'),
                         interval '1 minute') AS slots(slot)
    LEFT JOIN ebus USING (slot)
    LEFT JOIN aldora USING (slot)
) samples
CROSS JOIN LATERAL (
    WITH rows AS (
        SELECT time, time - lag(time, 1, w.from_at) OVER (ORDER BY time) AS gap
        FROM public.adaptive_heating_mvp
        WHERE time >= w.from_at AND time < w.until_at
    )
    SELECT count(*) AS decision_rows, max(time) AS last_decision_at,
           round(extract(epoch FROM greatest(max(gap),
                 w.until_at - COALESCE(max(time), w.from_at))) / 60, 1) AS max_silence_min
    FROM rows
) decisions
CROSS JOIN LATERAL (
    SELECT count(*) FILTER (WHERE sensation = 'too_cold') AS cold_reports,
           count(*) FILTER (WHERE sensation = 'too_hot') AS hot_reports,
           count(*) FILTER (WHERE sensation = 'ok') AS ok_reports
    FROM pilot_trial.aldora_cold_feedback
    WHERE observed_at >= w.from_at AND observed_at < w.until_at
) feedback
ORDER BY w.from_at;

\echo 'Leather: sampled minute means; day 07:00–23:00 Europe/London. Counts are not occupied minutes.'
WITH clipped AS (
    SELECT period_start, mode, phase, greatest(from_at, :'report_from'::timestamptz) AS from_at,
           least(until_at, :'report_until'::timestamptz) AS until_at
    FROM pilot_trial.comparison_windows
), windows AS (
    SELECT * FROM clipped WHERE from_at < until_at
)
SELECT w.period_start, w.mode, w.phase, leather.daypart, leather.minute_slots,
       leather.sampled_min, leather.missing_min, leather.mean_c, leather.min_c,
       leather.below_20_sampled_min, leather.day_above_21_sampled_min
FROM windows w
CROSS JOIN LATERAL (
    WITH readings AS (
        SELECT date_trunc('minute', time) AS slot, avg(temperature) AS c
        FROM public.emonth
        WHERE time >= w.from_at AND time < w.until_at AND temperature BETWEEN 0 AND 50
        GROUP BY 1
    ), joined AS (
        SELECT CASE WHEN (slot AT TIME ZONE 'Europe/London')::time >= time '07:00'
                      AND (slot AT TIME ZONE 'Europe/London')::time < time '23:00'
                    THEN 'day' ELSE 'night' END AS daypart, c
        FROM generate_series(date_trunc('minute', w.from_at),
                             date_trunc('minute', w.until_at - interval '1 microsecond'),
                             interval '1 minute') AS slots(slot)
        LEFT JOIN readings USING (slot)
    )
    SELECT daypart, count(*) AS minute_slots, count(c) AS sampled_min,
           count(*) - count(c) AS missing_min,
           round(avg(c)::numeric, 2) AS mean_c, round(min(c)::numeric, 2) AS min_c,
           CASE WHEN count(c) > 0 THEN count(*) FILTER (WHERE c < 20) END AS below_20_sampled_min,
           CASE WHEN daypart = 'day' AND count(c) > 0
                THEN count(*) FILTER (WHERE c > 21) END AS day_above_21_sampled_min
    FROM joined
    GROUP BY daypart
) leather
ORDER BY w.from_at, leather.daypart;

\echo 'Comfort feedback (ok is an explicit observation; no report is not confirmation of comfort).'
SELECT f.observation_id, f.person, f.room, f.sensation, f.observed_at, f.recorded_at,
       f.mode, f.phase, f.period_start,
       room.time AS prior_room_sample_at, room.temperature AS prior_room_c, f.note
FROM pilot_trial.feedback_attribution f
LEFT JOIN LATERAL (
    SELECT time, temperature FROM public.zigbee
    WHERE lower(f.room) = 'aldora' AND device = 'aldora_temp_humid' AND temperature BETWEEN 0 AND 50
      AND time <= f.observed_at AND time >= f.observed_at - interval '30 minutes'
    ORDER BY time DESC LIMIT 1
) room ON true
WHERE f.observed_at >= :'report_from'::timestamptz AND f.observed_at < :'report_until'::timestamptz
ORDER BY f.observed_at, f.observation_id;

\echo 'Fixed Vaillant timer opportunities (London 04–07, 13–16, 22–end of day); not predicted charge durations.'
WITH slices AS (
    SELECT period_start, mode, phase,greatest(from_at, :'report_from'::timestamptz) AS a,
           least(until_at, :'report_until'::timestamptz) AS b
    FROM pilot_trial.comparison_windows
), minutes AS (
    SELECT s.period_start,s.phase,date_trunc('minute',p.time) AS slot,
           bool_or(p.value='Warm_Water_Compressor_active') AS compressor
    FROM slices s JOIN public.ebusd_poll_text p ON p.time>=s.a AND p.time<s.b
    WHERE p.field='Statuscode' AND (p.value LIKE 'Heating_%' OR p.value LIKE 'Warm_Water_%'
          OR p.value LIKE '%Defrost%' OR p.value='Standby')
    GROUP BY 1,2,3
)
SELECT s.period_start,s.mode,s.phase,count(m.slot) AS observed_status_minutes,
       count(m.slot) FILTER (WHERE m.compressor AND extract(hour FROM m.slot AT TIME ZONE 'Europe/London') IN (4,5,6,13,14,15,22,23)) AS dhw_inside_window_samples,
       count(m.slot) FILTER (WHERE m.compressor AND extract(hour FROM m.slot AT TIME ZONE 'Europe/London') NOT IN (4,5,6,13,14,15,22,23)) AS dhw_outside_window_samples,
       round(v.litres::numeric,1) AS observed_register_advance_l,v.meter_pairs,v.meter_breaks
FROM slices s LEFT JOIN minutes m USING(period_start,phase)
CROSS JOIN LATERAL (
    WITH pairs AS (
        SELECT time-lag(time) OVER w AS dt,dhw_volume_v1-lag(dhw_volume_v1) OVER w AS dv
        FROM public.multical WHERE time>=s.a AND time<s.b WINDOW w AS (ORDER BY time)
    )
    SELECT sum(dv) FILTER (WHERE dt BETWEEN interval '0.000001s' AND interval '25s' AND dv>=0 AND dv<'Infinity') AS litres,
           count(*) FILTER (WHERE dt BETWEEN interval '0.000001s' AND interval '25s' AND dv>=0 AND dv<'Infinity') AS meter_pairs,
           count(*) FILTER (WHERE dt IS NOT NULL AND (dt>interval '25s' OR dv<0 OR dv IS NULL OR dv>='Infinity')) AS meter_breaks FROM pairs
) v WHERE s.a<s.b
GROUP BY s.period_start,s.mode,s.phase,s.a,v.litres,v.meter_pairs,v.meter_breaks ORDER BY s.a;
COMMIT;
