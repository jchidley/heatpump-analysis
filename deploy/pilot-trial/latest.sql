BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL TIME ZONE 'UTC';
SET LOCAL jit=off;
SET LOCAL statement_timeout='60s';
SELECT COALESCE(NULLIF(:'at', '')::timestamptz, transaction_timestamp()) AS as_of
\gset
SELECT :'as_of'::timestamptz <= transaction_timestamp() AS valid_time
\gset
\if :valid_time
\else
DO $$ BEGIN RAISE EXCEPTION 'Latest AT must be at or before now'; END $$;
\endif

SELECT :'as_of'::timestamptz AS as_of,
       CASE WHEN EXISTS(SELECT 1 FROM pilot_trial.trial WHERE finished_at<=:'as_of'::timestamptz)
            THEN 'ended' ELSE COALESCE(p.mode, 'unassigned') END AS recorded_mode,
       CASE WHEN p.mode = 'unverified' THEN 'unverified'
            WHEN p.mode IS NULL THEN 'unassigned'
            WHEN :'as_of'::timestamptz < p.carryover_until THEN 'carryover'
            ELSE 'post_carryover' END AS phase,
       p.from_at, p.until_at, p.start_evidence
FROM (SELECT 1) AS anchor
LEFT JOIN pilot_trial.timeline p
  ON tstzrange(p.from_at, p.until_at, '[)') @> :'as_of'::timestamptz;

\echo 'Latest source samples as of AT (freshness is not proof of controller ownership or health).'
WITH latest(source, stale_after, sample_at, value) AS (
    SELECT 'adaptive decision', interval '20 minutes', d.time, to_jsonb(d) - 'time'
    FROM (SELECT 1) a LEFT JOIN LATERAL (
        SELECT time, mode, action FROM public.adaptive_heating_mvp
        WHERE time <= :'as_of'::timestamptz ORDER BY time DESC LIMIT 1
    ) d ON true
    UNION ALL
    SELECT 'MID cumulative kWh', interval '2 minutes', m.time, to_jsonb(m."electric_Energy")
    FROM (SELECT 1) a LEFT JOIN LATERAL (
        SELECT time, "electric_Energy" FROM public.heatpump
        WHERE time <= :'as_of'::timestamptz AND "electric_Energy" IS NOT NULL
        ORDER BY time DESC LIMIT 1
    ) m ON true
    UNION ALL
    SELECT 'Leather C', interval '10 minutes', e.time, to_jsonb(e.temperature)
    FROM (SELECT 1) a LEFT JOIN LATERAL (
        SELECT time, temperature FROM public.emonth
        WHERE time <= :'as_of'::timestamptz AND temperature IS NOT NULL ORDER BY time DESC LIMIT 1
    ) e ON true
    UNION ALL
    SELECT 'Aldora C', interval '30 minutes', z.time, to_jsonb(z.temperature)
    FROM (SELECT 1) a LEFT JOIN LATERAL (
        SELECT time, temperature FROM public.zigbee
        WHERE time <= :'as_of'::timestamptz AND device = 'aldora_temp_humid' AND temperature IS NOT NULL
        ORDER BY time DESC LIMIT 1
    ) z ON true
    UNION ALL
    SELECT f.field, interval '2 minutes', b.time, to_jsonb(b.value)
    FROM (VALUES ('BuildingCircuitFlow'), ('OutsideTemp')) AS f(field)
    LEFT JOIN LATERAL (
        SELECT time, value FROM public.ebusd_poll
        WHERE time <= :'as_of'::timestamptz AND field = f.field AND value IS NOT NULL
        ORDER BY time DESC LIMIT 1
    ) b ON true
)
SELECT source, sample_at, date_trunc('second', :'as_of'::timestamptz - sample_at) AS age, value,
       CASE WHEN sample_at IS NULL THEN 'missing'
            WHEN :'as_of'::timestamptz - sample_at > stale_after THEN 'stale'
            ELSE 'recent' END AS freshness
FROM latest;

\echo 'Latest comfort feedback by observation time (no row means no report; ok is an explicit observation, not a verdict).'
SELECT observation_id, person, room, sensation, observed_at, recorded_at, mode, phase, period_start, note
FROM pilot_trial.feedback_attribution
WHERE observed_at <= :'as_of'::timestamptz
ORDER BY observed_at DESC, observation_id DESC LIMIT 1;

COMMIT;
