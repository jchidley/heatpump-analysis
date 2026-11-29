#!/usr/bin/env bash
# Produce an actual point-in-time artifact daily. Never change the plant or ledger.
set -euo pipefail
umask 077
root=$(cd "$(dirname "$0")/.." && pwd)
dir="${XDG_STATE_HOME:-$HOME/.local/state}/adaptive-heating-mvp/trial-reports"
mkdir -p "$dir"
out=$(mktemp "$dir/.writing.XXXXXXXX")
trap 'rm -f "$out"' EXIT
utc=$(date -u +%Y%m%dT%H%M%S%NZ)
{
    printf 'Review generated %s. Times GMT/UTC.\n' "$utc"
    bash "$root/scripts/pilot-trial.sh" latest
    bash "$root/scripts/pilot-trial.sh" report
    docker exec -i timescaledb psql -X -v ON_ERROR_STOP=1 -U energy -d energy < "$root/scripts/pilot-dhw-audit.sql"
    docker exec -i timescaledb psql -X -v ON_ERROR_STOP=1 -U energy -d energy <<'SQL'
WITH r AS (
    SELECT o.time, p.mode, o.controller->>'mode' AS seen,
           o.hot_water->>'charge_state' AS gauge
    FROM public.heating_pilot_observation o LEFT JOIN pilot_trial.timeline p
    ON tstzrange(p.from_at,p.until_at,'[)') @> o.time
    WHERE o.time >= now()-interval '24 hours'
)
SELECT mode AS ledger_mode,count(*) observations, min(time) AS first_seen,max(time) AS last_seen,
       count(*) FILTER(WHERE seen IS NULL) AS missing_controller,
       count(*) FILTER(WHERE gauge IS NULL) AS missing_hub,
       count(*) FILTER(WHERE gauge='unknown') AS unknown_or_bounded_quantity,
       count(*) FILTER(WHERE mode='vaillant' AND seen IS NOT NULL AND seen<>'disabled') AS non_disabled_in_vaillant
FROM r GROUP BY mode ORDER BY mode;
SQL
} > "$out"
ln "$out" "$dir/$utc.txt"
printf 'Archived %s/%s.txt\n' "$dir" "$utc"
