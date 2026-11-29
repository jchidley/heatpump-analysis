-- Additive only: a read-only plant observer, deliberately NOT the dhw checkpoint table.
CREATE TABLE IF NOT EXISTS public.heating_pilot_observation (
    time timestamptz PRIMARY KEY DEFAULT clock_timestamp(),
    controller jsonb CHECK (jsonb_typeof(controller) = 'object'),
    hot_water jsonb CHECK (jsonb_typeof(hot_water) = 'object')
);
