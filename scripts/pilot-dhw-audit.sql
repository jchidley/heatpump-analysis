-- Read-only, no synthetic litres. UTC; preceding 36 hours of compressor evidence.
-- A compressor episode is NOT a proxy for the estimator's own charge edges.
\pset pager off
BEGIN READ ONLY;
SET LOCAL TIME ZONE 'UTC';
SET LOCAL statement_timeout='15s';
WITH p AS (
    SELECT time,value,lag(time) OVER w AS prev_time,lag(value) OVER w AS prev
    FROM ebusd_poll_text
    WHERE field='Statuscode' AND time >= now()-interval '36 hours'
    WINDOW w AS (ORDER BY time)
), grouped AS (
    SELECT *,sum(CASE WHEN value IS DISTINCT FROM prev OR time-prev_time>interval '60s'
                      THEN 1 ELSE 0 END) OVER (ORDER BY time) AS g FROM p
), episodes AS (
    SELECT min(time) AS first_poll,max(time) AS last_poll,value,
           lead(min(time)) OVER (ORDER BY min(time)) AS next_poll,
           lead(value) OVER (ORDER BY min(time)) AS next_status
    FROM grouped GROUP BY g,value
), runs AS (
    SELECT *,lead(first_poll) OVER (ORDER BY first_poll) AS next_run
    FROM episodes WHERE value='Warm_Water_Compressor_active'
)
SELECT first_poll, last_poll,
       CASE WHEN next_poll IS NULL THEN 'no subsequent status yet'
            WHEN next_poll-last_poll>interval '60s' THEN 'gap after last active poll'
            ELSE next_status END AS subsequent_status,
       m.time AS meter_time,round(m.dhw_t1::numeric,2) AS outlet_at_first_poll_c,
       storage.max_lower AS highest_lower_c_while_sampled,
       h.first_full AS hub_full_checkpoint, h.last_null AS hub_last_null,
       round((v.hi-v.lo)::numeric,1) AS subsequent_meter_span_l
FROM runs r
LEFT JOIN LATERAL (
    SELECT time,dhw_t1 FROM multical WHERE time<=first_poll AND time>=first_poll-interval '25s'
    ORDER BY time DESC LIMIT 1
) m ON true
LEFT JOIN LATERAL (
    SELECT max(value) FILTER (WHERE value>0 AND value<100) AS max_lower FROM ebusd_poll
    WHERE field='HwcStorageTemp' AND time BETWEEN first_poll AND last_poll+interval '1s'
) storage ON true
LEFT JOIN LATERAL (
    SELECT min(time) FILTER(WHERE crossover AND charge_state='full' AND remaining_litres IS NOT NULL) AS first_full,
           max(time) FILTER(WHERE remaining_litres IS NULL) AS last_null FROM dhw
    WHERE time>=first_poll AND time<coalesce(next_run,now())
) h ON true
LEFT JOIN LATERAL (
    SELECT min(dhw_volume_v1) AS lo,max(dhw_volume_v1) AS hi FROM multical
    WHERE time>=next_poll AND time<coalesce(next_run,now())
) v ON true
ORDER BY first_poll DESC;
SELECT time,charge_state,remaining_litres,crossover FROM dhw ORDER BY time DESC,remaining_litres NULLS FIRST LIMIT 4;
SELECT time,controller->>'mode' AS heating,hot_water->>'charge_state' AS hub_state,
       hot_water->>'remaining_litres' AS point_l,hot_water->'remaining_litres_range' AS bounds_l,
       hot_water->>'multical_stale' AS meter_stale,hot_water->>'storage_unavailable' AS storage_unavailable,
       hot_water->>'charge_status_unavailable' AS status_unavailable
FROM heating_pilot_observation ORDER BY time DESC LIMIT 1;
COMMIT;
