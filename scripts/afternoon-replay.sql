-- Walk forward, predicting at 12:45 Europe/London. No actuator, ledger or DB writes.
-- Run with psql -X -qAt -v ON_ERROR_STOP=1 -f scripts/afternoon-replay.sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL TIME ZONE 'Europe/London';
SET LOCAL statement_timeout='90s';
SET LOCAL jit=off;
WITH days AS (
    SELECT d::date AS day,(d + interval '12h45m') AT TIME ZONE 'Europe/London' AS cut
    FROM generate_series(timestamp '2026-09-01',timestamp '2026-11-30',interval '1 day') d
), features AS MATERIALIZED (
    -- Only samples available by the decision timestamp. Never use today's
    -- observed afternoon weather, charge duration or future room temperature here.
    SELECT days.*, bus.tank,bus.air,water.draw,mode.value AS dhw_mode,
           lr.now_c AS leather, lr.now_c-lr.before_c AS trend, ar.temperature AS aldora
    FROM days
    CROSS JOIN LATERAL (
        SELECT max(value) FILTER (WHERE field='HwcStorageTemp' AND value BETWEEN 5 AND 65) AS tank,
               max(value) FILTER (WHERE field='OutsideTemp' AND value BETWEEN -25 AND 40 AND
                    (value=0 OR abs(value)>=1.17549435e-38)) AS air
        FROM (SELECT DISTINCT ON(field) field,value FROM ebusd_poll
              WHERE time BETWEEN cut-interval '2m' AND cut AND field IN ('HwcStorageTemp','OutsideTemp')
              ORDER BY field,time DESC) z
    ) bus
    LEFT JOIN LATERAL (SELECT value FROM ebusd_poll_text WHERE field='HwcMode'
                       -- Configuration is polled every five minutes, not every 30 seconds.
                       AND time BETWEEN cut-interval '10m' AND cut ORDER BY time DESC LIMIT 1) mode ON true
    CROSS JOIN LATERAL (
        -- Meter-register advance, not remaining usable litres. Reject resets/gaps.
        WITH pairs AS (
            SELECT time,dhw_volume_v1-lag(dhw_volume_v1) OVER w AS dv,time-lag(time) OVER w AS dt
            FROM multical WHERE time BETWEEN cut-interval '60m' AND cut AND dhw_volume_v1 IS NOT NULL
            WINDOW w AS (ORDER BY time)
        )
        SELECT CASE WHEN max(time)-min(time)>=interval '59m' AND max(dt)<=interval '60s'
                         AND min(dv)>=0 AND sum(dv) BETWEEN 0 AND 1000 THEN sum(dv) END AS draw
        FROM pairs
    ) water
    CROSS JOIN LATERAL (
        SELECT avg(temperature) FILTER (WHERE time>=cut-interval '5m') AS now_c,
               avg(temperature) FILTER (WHERE time BETWEEN cut-interval '65m' AND cut-interval '55m') AS before_c
        FROM emonth WHERE time BETWEEN cut-interval '65m' AND cut AND temperature BETWEEN 5 AND 35
    ) lr
    LEFT JOIN LATERAL (SELECT temperature FROM zigbee WHERE device='aldora_temp_humid'
                       AND time BETWEEN cut-interval '30m' AND cut ORDER BY time DESC LIMIT 1) ar ON true
), outcomes AS MATERIALIZED (
    -- These columns are labels. Allowed for fitting only from *earlier days*.
    SELECT f.day,st.*,r.*,a.*,grid.*,battery.*, f.leather base_l, f.aldora base_a
    FROM features f
    CROSS JOIN LATERAL (
        WITH pts AS MATERIALIZED (
            SELECT time,value,time-lag(time) OVER (ORDER BY time) AS gap
            FROM ebusd_poll_text WHERE field='Statuscode' AND
                time BETWEEN cut+interval '14m' AND cut+interval '6h15m'
                AND (value LIKE 'Heating_%' OR value LIKE 'Warm_Water_%' OR value IN ('Standby','Deicing_active','Defrost_active'))
        ), win AS (
            SELECT count(distinct date_trunc('minute',time)) FILTER (WHERE time>=cut+interval '15m'
                        AND time<cut+interval '3h15m') AS minutes,
                   max(gap) FILTER (WHERE time<cut+interval '3h16m') AS max_gap,
                   max(time) FILTER (WHERE time>=cut+interval '15m' AND time<cut+interval '3h15m'
                        AND value='Warm_Water_Compressor_active') AS last_dhw
            FROM pts
        ), edges AS (
            SELECT win.*, (SELECT min(time) FROM pts WHERE time>last_dhw
                AND value<>'Warm_Water_Compressor_active') AS ended FROM win
        ), recovered AS (
            SELECT edges.*, (SELECT min(time) FROM pts WHERE time>=ended AND value='Heating_Compressor_active') AS resumed
            FROM edges
        )
        SELECT CASE WHEN minutes>=176 AND max_gap<=interval '2m' THEN last_dhw IS NOT NULL END AS charged,
               CASE WHEN minutes>=176 AND max_gap<=interval '2m' AND NOT EXISTS (
                   SELECT FROM pts WHERE time>last_dhw AND time<=ended AND gap>interval '60s')
                   THEN extract(epoch FROM ended-(cut+interval '15m'))/60 END AS end_m,
               CASE WHEN minutes>=176 AND max_gap<=interval '2m' AND NOT EXISTS (
                   SELECT FROM pts WHERE time>last_dhw AND time<=resumed AND gap>interval '60s')
                   THEN extract(epoch FROM resumed-(cut+interval '15m'))/60 END AS resume_m
        FROM recovered
    ) st
    CROSS JOIN LATERAL (
        SELECT CASE WHEN count(*) FILTER (WHERE slot>=cut+interval '15m' AND slot<cut+interval '3h15m')>=171
                    THEN min(c) FILTER (WHERE slot>=cut+interval '15m' AND slot<cut+interval '3h15m') END AS cosy_low,
               avg(c) FILTER (WHERE slot BETWEEN cut+interval '3h10m' AND cut+interval '3h20m') AS l16,
               avg(c) FILTER (WHERE slot BETWEEN cut+interval '6h10m' AND cut+interval '6h20m') AS l19,
               CASE WHEN count(*) FILTER (WHERE slot>=cut+interval '3h15m' AND slot<cut+interval '6h15m')>=171
                    THEN min(c) FILTER (WHERE slot>=cut+interval '3h15m' AND slot<cut+interval '6h15m') END AS peak_low
        FROM (SELECT date_trunc('minute',time) AS slot, avg(temperature) AS c FROM emonth
              WHERE time BETWEEN cut+interval '15m' AND cut+interval '6h20m'
                AND temperature BETWEEN 5 AND 35 GROUP BY 1) z
    ) r
    CROSS JOIN LATERAL (
        SELECT avg(temperature) FILTER (WHERE time BETWEEN cut+interval '3h' AND cut+interval '3h30m') AS a16,
               avg(temperature) FILTER (WHERE time BETWEEN cut+interval '6h' AND cut+interval '6h30m') AS a19
        FROM zigbee WHERE time BETWEEN cut+interval '3h' AND cut+interval '6h30m'
           AND device='aldora_temp_humid' AND temperature BETWEEN 5 AND 35
    ) a
    CROSS JOIN LATERAL (
        WITH pairs AS (
            SELECT "grid_import_Wh"-lag("grid_import_Wh") OVER w AS wh,
                   extract(epoch FROM time-lag(time) OVER w) AS sec
            FROM tesla WHERE time>=cut+interval '3h15m' AND time<cut+interval '6h15m'
                AND "grid_import_Wh" IS NOT NULL WINDOW w AS (ORDER BY time)
        )
        SELECT CASE WHEN min(wh)>=0 AND sum(sec) FILTER(WHERE sec<=60)>=0.98*10800
                    THEN sum(wh) FILTER(WHERE sec<=60)/1000.0 END AS grid_kwh FROM pairs
    ) grid
    CROSS JOIN LATERAL (
        -- Actual late-evening exposure, not an input known at 12:45. Exclude
        -- poorly covered evenings. Zero available energy is the reserve, not 0% SoC.
        SELECT CASE WHEN count(DISTINCT date_trunc('minute',time))>=171 THEN
                       min("available_above_reserve_kWh") END AS min_spare_kwh
        FROM tesla WHERE time>=cut+interval '6h15m' AND time<cut+interval '9h15m'
          AND "available_above_reserve_kWh" BETWEEN 0 AND 100
    ) battery
), forecasts AS (
    SELECT f.*,h.*,r.*,baseline.end_median
    FROM features f
    -- Five closest earlier afternoons in the same cylinder mode. Distance units
    -- are fixed for this exploratory replay; no fitting to November errors.
    CROSS JOIN LATERAL (
        SELECT count(*) AS n, avg(charged::int) AS prob,
               percentile_cont(.5) WITHIN GROUP (ORDER BY end_m) AS typical_end,
               percentile_cont(.5) WITHIN GROUP (ORDER BY resume_m) AS typical_resume
        FROM (SELECT o.charged,o.end_m,o.resume_m FROM features p JOIN outcomes o USING(day)
              WHERE p.day<f.day AND p.day>=f.day-60 AND p.dhw_mode=f.dhw_mode AND o.charged IS NOT NULL
                AND p.tank IS NOT NULL AND f.tank IS NOT NULL AND p.draw IS NOT NULL AND f.draw IS NOT NULL
                AND p.air IS NOT NULL AND f.air IS NOT NULL
              ORDER BY abs(p.tank-f.tank)/3+abs(p.draw-f.draw)/40+abs(p.air-f.air)/5,p.day DESC LIMIT 5) z
    ) h
    CROSS JOIN LATERAL (
        SELECT count(*) AS rn, f.leather+avg(l16-base_l) AS pred16, f.leather+avg(l19-base_l) AS pred19,
               f.leather+avg(peak_low-base_l) AS pred_low,
               f.leather+avg(cosy_low-base_l) AS pred_cosy,
               CASE WHEN count(a16-base_a)>=3 AND f.aldora BETWEEN 5 AND 35 THEN f.aldora+avg(a16-base_a) END AS pred_a16,
               CASE WHEN count(a19-base_a)>=3 AND f.aldora BETWEEN 5 AND 35 THEN f.aldora+avg(a19-base_a) END AS pred_a19
        FROM (SELECT o.* FROM features p JOIN outcomes o USING(day)
              WHERE p.day<f.day AND p.day>=f.day-60 AND o.l16 IS NOT NULL AND o.l19 IS NOT NULL AND o.peak_low IS NOT NULL AND o.cosy_low IS NOT NULL
                AND o.charged IS NOT NULL AND p.dhw_mode=f.dhw_mode AND p.leather IS NOT NULL AND f.leather IS NOT NULL
                AND p.trend IS NOT NULL AND f.trend IS NOT NULL AND p.air IS NOT NULL AND f.air IS NOT NULL AND h.n=5
              ORDER BY abs(p.leather-f.leather)/.5+abs(p.trend-f.trend)/.3+abs(p.air-f.air)/3
                       +abs(o.charged::int-h.prob),p.day DESC LIMIT 5) z
    ) r
    CROSS JOIN LATERAL (
        SELECT percentile_cont(.5) WITHIN GROUP (ORDER BY o.end_m) AS end_median
        FROM outcomes o JOIN features p USING(day) WHERE p.day<f.day AND p.day>=f.day-60
          AND p.dhw_mode=f.dhw_mode AND o.charged
    ) baseline
    WHERE f.day BETWEEN date '2026-11-01' AND date '2026-11-30'
), scored AS (
    SELECT f.day,f.air,f.leather,f.aldora, CASE WHEN n=5 THEN prob>=.5 END AS expected_charge,
           o.charged, CASE WHEN n=5 AND prob>=.5 THEN typical_end END AS predicted_end,o.end_m,end_median,
           CASE WHEN n=5 AND prob>=.5 THEN typical_resume END AS predicted_resume,o.resume_m,
           CASE WHEN rn=5 THEN pred16 END AS p16,o.l16, CASE WHEN rn=5 THEN pred19 END AS p19,o.l19,
           CASE WHEN rn=5 THEN pred_low END AS p_low,o.peak_low,
           CASE WHEN rn=5 THEN pred_cosy END AS p_cosy,o.cosy_low,o.grid_kwh,o.min_spare_kwh,
           CASE WHEN rn=5 THEN pred_a16 END AS pa16,o.a16, CASE WHEN rn=5 THEN pred_a19 END AS pa19,o.a19
    FROM forecasts f LEFT JOIN outcomes o USING(day)
)
SELECT row_to_json(result) FROM (
    SELECT count(*) days,count(expected_charge) predictions,count(charged) observed_status,
           count(*) FILTER (WHERE charged AND expected_charge) hits,
           count(*) FILTER (WHERE NOT charged AND expected_charge) false_alarms,
           count(*) FILTER (WHERE charged AND NOT expected_charge) missed,
           count(*) FILTER (WHERE NOT charged AND NOT expected_charge) correct_no,
           count(predicted_end-end_m) end_pairs,round(avg(abs(predicted_end-end_m))::numeric,1) end_mae_minutes,
           round(avg(abs(end_median-end_m)) FILTER(WHERE predicted_end IS NOT NULL)::numeric,1) history_end_mae_minutes,
           count(predicted_resume-resume_m) resume_pairs,round(avg(abs(predicted_resume-resume_m))::numeric,1) resume_mae_minutes,
           count(p_cosy-cosy_low) cosy_pairs, count(*) FILTER (WHERE p_cosy<20 AND cosy_low<20) cosy_hits,
           count(*) FILTER (WHERE p_cosy>=20 AND cosy_low<20) cosy_misses,
           count(*) FILTER (WHERE p_cosy<20 AND cosy_low>=20) cosy_false_alarms,
           count(*) FILTER (WHERE round(l16::numeric,2)>21) above_band_at_16,
           count(min_spare_kwh) reserve_days,count(*) FILTER (WHERE min_spare_kwh=0) evenings_at_reserve,
           count(*) FILTER (WHERE min_spare_kwh<=0.5) evenings_within_half_kwh,
           round(min(a16)::numeric,1) min_aldora_16,round(min(a19)::numeric,1) min_aldora_19,
           count(grid_kwh) grid_days,round(percentile_cont(.5) WITHIN GROUP (ORDER BY grid_kwh)::numeric,3) median_peak_grid_kwh,
           count(p_low-peak_low) comfort_pairs,count(*) FILTER (WHERE p_low<20 AND peak_low<20) cold_hits,
           count(*) FILTER (WHERE p_low>=20 AND peak_low<20) cold_misses,
           count(*) FILTER (WHERE p_low<20 AND peak_low>=20) cold_false_alarms,
           count(*) FILTER (WHERE p_low>=20 AND peak_low>=20) correct_no_cold,
           round(avg(abs(p16-l16))::numeric,2) mae_16,round(avg(abs(leather-l16)) FILTER(WHERE p16 IS NOT NULL)::numeric,2) unchanged_mae_16,
           round(avg(abs(p19-l19))::numeric,2) mae_19,round(avg(abs(leather-l19)) FILTER(WHERE p19 IS NOT NULL)::numeric,2) unchanged_mae_19,
           count(pa19-a19) aldora_pairs19,round(avg(abs(pa19-a19))::numeric,2) aldora_mae19,
           round(avg(abs(aldora-a19)) FILTER(WHERE pa19 IS NOT NULL)::numeric,2) aldora_unchanged_mae19,
           (SELECT json_agg(row_to_json(s) ORDER BY s.day) FROM scored s) daily
    FROM scored
) result;
COMMIT;
