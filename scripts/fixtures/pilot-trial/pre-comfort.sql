-- Pre-comfort feedback schema, reduced to the objects the upgrade must preserve.
CREATE SCHEMA pilot_trial;
CREATE TABLE pilot_trial.trial (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE TABLE IF NOT EXISTS pilot_trial.aldora_cold_feedback (
    observation_id text PRIMARY KEY CHECK (observation_id ~ '^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$'),
    observed_at timestamptz NOT NULL CHECK (isfinite(observed_at)),
    note text NOT NULL DEFAULT '' CHECK (length(note) <= 500 AND note !~ '[[:cntrl:]]'),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    trial boolean NOT NULL DEFAULT true REFERENCES pilot_trial.trial(singleton)
);
CREATE INDEX IF NOT EXISTS aldora_cold_feedback_time_idx
    ON pilot_trial.aldora_cold_feedback (observed_at DESC, observation_id DESC);

CREATE OR REPLACE FUNCTION pilot_trial.record_aldora_cold(
    p_id text, p_observed_at timestamptz, p_note text
) RETURNS pilot_trial.aldora_cold_feedback
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    prior pilot_trial.aldora_cold_feedback;
BEGIN
    IF p_observed_at IS NULL OR NOT isfinite(p_observed_at)
       OR p_observed_at > statement_timestamp() THEN
        RAISE EXCEPTION 'Observation time must be at or before now';
    END IF;
    PERFORM 1 FROM pilot_trial.trial WHERE singleton;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'Start the trial before recording feedback';
    END IF;

    INSERT INTO pilot_trial.aldora_cold_feedback (observation_id, observed_at, note)
    VALUES (p_id, p_observed_at, p_note)
    ON CONFLICT (observation_id) DO NOTHING;
    SELECT * INTO STRICT prior FROM pilot_trial.aldora_cold_feedback WHERE observation_id = p_id;
    IF (prior.observed_at, prior.note) IS DISTINCT FROM (p_observed_at, p_note) THEN
        RAISE EXCEPTION 'Feedback ID % is already in use with different details', p_id;
    END IF;
    RETURN prior;
END;
$$;

-- Exact old columns and types; there are no verified periods in this fixture.
CREATE VIEW pilot_trial.feedback_attribution AS
SELECT observation_id, observed_at, recorded_at, note, 'unassigned'::text AS mode,
       'unassigned'::text AS phase, NULL::timestamptz AS period_start
FROM pilot_trial.aldora_cold_feedback;

INSERT INTO pilot_trial.trial DEFAULT VALUES;
INSERT INTO pilot_trial.aldora_cold_feedback (observation_id, observed_at, note, recorded_at)
VALUES ('historical', '2024-10-27 13:00Z', 'Original note', '2024-10-27 15:00Z');
