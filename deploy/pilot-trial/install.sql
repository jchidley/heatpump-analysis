BEGIN;
-- Serialize repeated/concurrent installation without touching telemetry objects.
SELECT pg_advisory_xact_lock(929011, 1);
CREATE SCHEMA IF NOT EXISTS pilot_trial;

CREATE TABLE IF NOT EXISTS pilot_trial.trial (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

-- Additive migration for the already-running November pilot.
ALTER TABLE pilot_trial.trial ADD COLUMN IF NOT EXISTS finished_at timestamptz
    CHECK (isfinite(finished_at));

CREATE TABLE IF NOT EXISTS pilot_trial.period (
    started_at timestamptz PRIMARY KEY CHECK (isfinite(started_at)),
    trial boolean NOT NULL DEFAULT true REFERENCES pilot_trial.trial(singleton),
    mode text NOT NULL CHECK (mode IN ('vaillant', 'adaptive')),
    start_evidence text NOT NULL CHECK (length(btrim(start_evidence)) BETWEEN 1 AND 500 AND start_evidence !~ '[[:cntrl:]]'),
    start_recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    ended_at timestamptz UNIQUE CHECK (isfinite(ended_at) AND ended_at > started_at),
    end_evidence text CHECK (length(btrim(end_evidence)) BETWEEN 1 AND 500 AND end_evidence !~ '[[:cntrl:]]'),
    end_recorded_at timestamptz,
    CHECK ((ended_at IS NULL) = (end_evidence IS NULL)),
    CHECK ((ended_at IS NULL) = (end_recorded_at IS NULL)),
    EXCLUDE USING gist (tstzrange(started_at, ended_at, '[)') WITH &&)
);

-- Keep the original physical table and composite type for deployed callers.
-- It now holds all observations; the historical rows retain their timestamps
-- and notes, with a NULL room because no room was explicitly recorded.
CREATE TABLE IF NOT EXISTS pilot_trial.aldora_cold_feedback (
    observation_id text PRIMARY KEY CHECK (observation_id ~ '^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$'),
    observed_at timestamptz NOT NULL CHECK (isfinite(observed_at)),
    note text NOT NULL DEFAULT '' CHECK (length(note) <= 500 AND note !~ '[[:cntrl:]]'),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    trial boolean NOT NULL DEFAULT true REFERENCES pilot_trial.trial(singleton)
);
CREATE INDEX IF NOT EXISTS aldora_cold_feedback_time_idx
    ON pilot_trial.aldora_cold_feedback (observed_at DESC, observation_id DESC);

CREATE OR REPLACE FUNCTION pilot_trial.trim_feedback_room(p_room text)
RETURNS text LANGUAGE sql IMMUTABLE STRICT SET search_path = pg_catalog AS $$
    -- Unicode White_Space, matching Rust str::trim (including NBSP).
    SELECT btrim(p_room, U&'\0009\000A\000B\000C\000D\0020\0085\00A0\1680\2000\2001\2002\2003\2004\2005\2006\2007\2008\2009\200A\2028\2029\202F\205F\3000');
$$;

ALTER TABLE pilot_trial.aldora_cold_feedback
    ADD COLUMN IF NOT EXISTS person text NOT NULL DEFAULT 'Aldora'
        CHECK (person IN ('Jack', 'Carol', 'Elvina', 'Aldora', 'Sterling')),
    ADD COLUMN IF NOT EXISTS room text
        CHECK (room = pilot_trial.trim_feedback_room(room)
               AND length(room) BETWEEN 1 AND 80
               AND room !~ U&'[\0001-\001F\007F-\009F]'),
    ADD COLUMN IF NOT EXISTS sensation text NOT NULL DEFAULT 'too_cold';

-- Install the widened check before retiring the original inline check. Both
-- changes are transactional and serialized by the installer lock above.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conrelid = 'pilot_trial.aldora_cold_feedback'::regclass
          AND conname = 'comfort_feedback_sensation_check'
    ) THEN
        ALTER TABLE pilot_trial.aldora_cold_feedback
            ADD CONSTRAINT comfort_feedback_sensation_check
            CHECK (sensation IN ('too_hot', 'too_cold', 'ok')
                   AND (room IS NOT NULL OR (person = 'Aldora' AND sensation = 'too_cold')));
    END IF;
END;
$$;

ALTER TABLE pilot_trial.aldora_cold_feedback
    DROP CONSTRAINT IF EXISTS aldora_cold_feedback_check;

-- Start creates the singleton and its first period atomically. Open requires a
-- closed predecessor. Both serialize with close via the singleton row lock.
CREATE OR REPLACE FUNCTION pilot_trial.open_period(
    p_mode text, p_at timestamptz, p_evidence text, p_initial boolean
) RETURNS pilot_trial.period
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    first_start timestamptz;
    latest pilot_trial.period;
    prior pilot_trial.period;
BEGIN
    IF p_at IS NULL OR NOT isfinite(p_at) OR p_at > statement_timestamp() THEN
        RAISE EXCEPTION 'Period start must be a verified timestamp at or before now';
    END IF;
    IF p_initial THEN
        INSERT INTO pilot_trial.trial DEFAULT VALUES ON CONFLICT DO NOTHING;
    END IF;
    PERFORM 1 FROM pilot_trial.trial WHERE singleton FOR UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'No trial yet: use start for the first verified period';
    END IF;

    SELECT min(started_at) INTO first_start FROM pilot_trial.period;
    SELECT * INTO prior FROM pilot_trial.period WHERE started_at = p_at;
    IF FOUND THEN
        IF (prior.mode, prior.start_evidence, p_at = first_start)
           IS DISTINCT FROM (p_mode, p_evidence, p_initial) THEN
            RAISE EXCEPTION 'A period already starts at % with different details', p_at;
        END IF;
        RETURN prior;
    END IF;
    IF EXISTS (SELECT 1 FROM pilot_trial.trial WHERE finished_at IS NOT NULL) THEN
        RAISE EXCEPTION 'This trial has been ended by the operator';
    END IF;
    IF p_initial AND first_start IS NOT NULL THEN
        RAISE EXCEPTION 'The trial already exists: use close/open to record another period';
    END IF;
    SELECT * INTO latest FROM pilot_trial.period ORDER BY started_at DESC LIMIT 1;
    IF FOUND AND (latest.ended_at IS NULL OR p_at < latest.ended_at) THEN
        RAISE EXCEPTION 'Close the current period first; the next start must be at or after its end';
    END IF;
    INSERT INTO pilot_trial.period (started_at, mode, start_evidence)
    VALUES (p_at, p_mode, p_evidence) RETURNING * INTO prior;
    RETURN prior;
END;
$$;

CREATE OR REPLACE FUNCTION pilot_trial.close_period(p_at timestamptz, p_evidence text)
RETURNS pilot_trial.period
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    prior pilot_trial.period;
BEGIN
    IF p_at IS NULL OR NOT isfinite(p_at) OR p_at > statement_timestamp() THEN
        RAISE EXCEPTION 'Period end must be a verified timestamp at or before now';
    END IF;
    PERFORM 1 FROM pilot_trial.trial WHERE singleton FOR UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'No trial yet';
    END IF;

    SELECT * INTO prior FROM pilot_trial.period WHERE ended_at = p_at;
    IF FOUND THEN
        IF prior.end_evidence IS DISTINCT FROM p_evidence THEN
            RAISE EXCEPTION 'A period already ends at % with different evidence', p_at;
        END IF;
        RETURN prior;
    END IF;
    UPDATE pilot_trial.period
    SET ended_at = p_at, end_evidence = p_evidence, end_recorded_at = clock_timestamp()
    WHERE ended_at IS NULL AND started_at < p_at
    RETURNING * INTO prior;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'No open period with start strictly before %', p_at;
    END IF;
    RETURN prior;
END;
$$;

CREATE OR REPLACE FUNCTION pilot_trial._record_feedback(
    p_id text, p_observed_at timestamptz, p_person text, p_room text, p_sensation text, p_note text
) RETURNS pilot_trial.aldora_cold_feedback
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    prior pilot_trial.aldora_cold_feedback;
BEGIN
    IF p_observed_at IS NULL OR NOT isfinite(p_observed_at)
       OR p_observed_at > statement_timestamp() THEN
        RAISE EXCEPTION 'Observation time must be at or before now' USING ERRCODE = '22023';
    END IF;
    PERFORM 1 FROM pilot_trial.trial WHERE singleton;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'Start the trial before recording feedback';
    END IF;

    INSERT INTO pilot_trial.aldora_cold_feedback (observation_id, observed_at, person, room, sensation, note)
    VALUES (p_id, p_observed_at, p_person, p_room, p_sensation, p_note)
    ON CONFLICT (observation_id) DO NOTHING;
    SELECT * INTO STRICT prior FROM pilot_trial.aldora_cold_feedback WHERE observation_id = p_id;
    IF (prior.observed_at, prior.person, prior.room, prior.sensation, prior.note)
       IS DISTINCT FROM (p_observed_at, p_person, p_room, p_sensation, p_note) THEN
        RAISE EXCEPTION 'Feedback ID is already in use with different details' USING ERRCODE = '23505';
    END IF;
    RETURN prior;
END;
$$;

CREATE OR REPLACE FUNCTION pilot_trial.record_feedback(
    p_id text, p_observed_at timestamptz, p_person text, p_room text, p_sensation text
) RETURNS pilot_trial.aldora_cold_feedback
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF p_room IS NULL THEN
        RAISE EXCEPTION 'Room is required for comfort feedback' USING ERRCODE = '23502';
    END IF;
    RETURN pilot_trial._record_feedback(
        p_id, p_observed_at, p_person, pilot_trial.trim_feedback_room(p_room), p_sensation, '');
END;
$$;

CREATE OR REPLACE FUNCTION pilot_trial.record_aldora_cold(
    p_id text, p_observed_at timestamptz, p_note text
) RETURNS pilot_trial.aldora_cold_feedback
LANGUAGE sql SET search_path = pg_catalog AS $$
    SELECT * FROM pilot_trial._record_feedback(p_id, p_observed_at, 'Aldora', NULL, 'too_cold', p_note);
$$;

-- Manual end is distinct from returning to Vaillant for another control day.
-- Only a verified, open Vaillant period may finish the study. All timestamps,
-- checks and the close share the same row lock as other ledger transitions.
CREATE OR REPLACE FUNCTION pilot_trial.finish(p_at timestamptz, p_evidence text)
RETURNS timestamptz LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE done timestamptz;
BEGIN
    SELECT finished_at INTO done FROM pilot_trial.trial WHERE singleton FOR UPDATE;
    IF NOT FOUND THEN RAISE EXCEPTION 'No trial to finish'; END IF;
    IF done IS NOT NULL THEN RETURN done; END IF;
    IF NOT EXISTS (SELECT 1 FROM pilot_trial.period WHERE ended_at IS NULL AND mode='vaillant') THEN
        RAISE EXCEPTION 'Verify hand-back and open a Vaillant period before ending the trial';
    END IF;
    PERFORM pilot_trial.close_period(p_at,p_evidence);
    UPDATE pilot_trial.trial SET finished_at=p_at WHERE singleton;
    RETURN p_at;
END;
$$;

CREATE OR REPLACE VIEW pilot_trial.timeline AS
WITH ordered AS (
    SELECT *, lead(started_at) OVER (ORDER BY started_at) AS next_start
    FROM pilot_trial.period
)
SELECT started_at AS from_at, ended_at AS until_at, mode,
       started_at + interval '24 hours' AS carryover_until, start_evidence, end_evidence
FROM ordered
UNION ALL
SELECT ended_at, next_start, 'unverified', NULL, NULL, NULL
FROM ordered
WHERE ended_at IS NOT NULL AND (next_start IS NULL OR ended_at < next_start)
  AND NOT EXISTS (SELECT 1 FROM pilot_trial.trial WHERE finished_at = ended_at);

CREATE OR REPLACE VIEW pilot_trial.comparison_windows AS
SELECT p.from_at AS period_start, p.mode, part.phase, part.from_at, part.until_at
FROM pilot_trial.timeline p
CROSS JOIN LATERAL (VALUES
    ('carryover', p.from_at, least(p.until_at, p.carryover_until)),
    ('post_carryover', p.carryover_until, p.until_at)
) AS part(phase, from_at, until_at)
WHERE p.mode IN ('vaillant', 'adaptive')
  AND (part.until_at IS NULL OR part.from_at < part.until_at);

CREATE OR REPLACE VIEW pilot_trial.feedback_attribution AS
SELECT f.observation_id, f.observed_at, f.recorded_at, f.note,
       COALESCE(p.mode, 'unassigned') AS mode,
       CASE WHEN p.mode = 'unverified' THEN 'unverified'
            WHEN p.mode IS NULL THEN 'unassigned'
            WHEN f.observed_at < p.carryover_until THEN 'carryover'
            ELSE 'post_carryover' END AS phase,
       CASE WHEN p.mode IN ('vaillant', 'adaptive') THEN p.from_at END AS period_start,
       f.person, f.room, f.sensation
FROM pilot_trial.aldora_cold_feedback f
LEFT JOIN pilot_trial.timeline p
  ON tstzrange(p.from_at, p.until_at, '[)') @> f.observed_at;

COMMIT;
