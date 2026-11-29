#!/usr/bin/env bash
# Collect actual operator-facing status, not a simulation. Both GETs read cached
# state; do not substitute /api/dhw/status, which initiates fresh bus reads.
set -euo pipefail
snapshot() {
    local value
    if value=$(curl --noproxy '*' --fail --silent --max-time 4 --max-filesize 16384 "$1"); then
        printf '%s' "$value"
    fi
}
controller=$(snapshot 'http://127.0.0.1:3031/status')
water=$(snapshot 'http://127.0.0.1:3030/api/hot-water')
docker exec -i timescaledb psql -X -q -v ON_ERROR_STOP=1 -U energy -d energy \
    -v ctl="$controller" -v water="$water" <<'SQL'
WITH decoded AS (
    SELECT CASE WHEN :'ctl' IS JSON OBJECT THEN :'ctl'::jsonb END AS c,
           CASE WHEN :'water' IS JSON OBJECT THEN :'water'::jsonb END AS w
)
INSERT INTO public.heating_pilot_observation(controller, hot_water)
SELECT CASE WHEN jsonb_typeof(c->'mode') = 'string' THEN c END,
       CASE WHEN w->'ok' = 'true'::jsonb AND w ? 'remaining_litres' THEN w END
FROM decoded;
SQL
