-- Ledger DDL from 1033f75's installer, through the original comfort check.
-- In particular, keep the inline CHECK so Postgres generates its deployed name.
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
    ADD COLUMN IF NOT EXISTS sensation text NOT NULL DEFAULT 'too_cold'
        CHECK (sensation IN ('too_hot', 'too_cold')
               AND (room IS NOT NULL OR (person = 'Aldora' AND sensation = 'too_cold')));

INSERT INTO pilot_trial.trial DEFAULT VALUES;
INSERT INTO pilot_trial.aldora_cold_feedback
    (observation_id, observed_at, recorded_at, person, room, sensation, note)
VALUES
    ('historical', '2024-10-27 13:00Z', '2024-10-27 15:00Z', 'Aldora', NULL, 'too_cold', 'Original note'),
    ('deployed-hot', '2024-10-27 14:00Z', '2024-10-27 15:01Z', 'Carol', 'Study', 'too_hot', ''),
    ('deployed-cold', '2024-10-27 14:15Z', '2024-10-27 15:02Z', 'Sterling', 'Dining room', 'too_cold', '');

COMMIT;
