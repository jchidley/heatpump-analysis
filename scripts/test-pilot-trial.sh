#!/usr/bin/env bash
set -euo pipefail

# No port, volume, production connection, or existing container is used.
runtime="$(command -v "${CONTAINER_RUNTIME:-docker}")"
image=docker.io/timescale/timescaledb:2.17.2-pg16
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
container=''
cleanup() {
    if [[ -n $container ]]; then "$runtime" rm -f -v "$container" >/dev/null; fi
    rm -rf -- "$tmp"
}
trap cleanup EXIT

container="$("$runtime" run --detach --network none --env POSTGRES_USER=energy \
    --env POSTGRES_DB=energy --env POSTGRES_HOST_AUTH_METHOD=trust "$image")"
p() { "$runtime" exec -i "$container" psql -X -w -U energy -d energy -v ON_ERROR_STOP=1 "$@"; }
for ((i=0; i<60; i++)); do
    # The entrypoint's temporary init server listens only on a socket.
    if "$runtime" exec "$container" pg_isready -q -h 127.0.0.1 -U energy -d energy; then break; fi
    sleep 1
done
if ! "$runtime" exec "$container" pg_isready -q -h 127.0.0.1 -U energy -d energy; then
    "$runtime" logs "$container" >&2
    exit 1
fi

# Route both CLI transports to this *specific new container*, even if this test
# is run on a host that also has a production timescaledb container.
export TEST_PILOT_RUNTIME="$runtime"
export TEST_PILOT_CONTAINER="$container"
cat > "$tmp/docker" <<'SH'
#!/usr/bin/env bash
set -eu
[[ $1 == exec && $2 == -i && $3 == timescaledb && $4 == psql ]]
shift 4
exec "$TEST_PILOT_RUNTIME" exec -i "$TEST_PILOT_CONTAINER" psql -At -F '|' "$@"
SH
cat > "$tmp/psql" <<'SH'
#!/usr/bin/env bash
set -eu
[[ $1 == '--dbname=dbname=energy user=energy' ]]
exec "$TEST_PILOT_RUNTIME" exec -i "$TEST_PILOT_CONTAINER" psql -At -F '|' "$@"
SH
chmod +x "$tmp/docker" "$tmp/psql"
export PATH="$tmp:$PATH"
cli() { TIMESCALEDB_CONNINFO='dbname=energy user=energy' bash "$root/scripts/pilot-trial.sh" "$@"; }
reject() {
    if cli "$@" >"$tmp/rejected" 2>&1; then
        echo "Expected rejection: $*" >&2; exit 1
    fi
}
has() {
    if ! grep -F -- "$2" "$1" >/dev/null; then
        printf 'Missing expected output: %s\n' "$2" >&2
        cat "$1" >&2
        exit 1
    fi
}

p -q <<'SQL'
CREATE EXTENSION IF NOT EXISTS timescaledb;
CREATE TABLE public.heatpump (time timestamptz PRIMARY KEY, "electric_Energy" double precision);
CREATE TABLE public.emonth (time timestamptz PRIMARY KEY, temperature double precision);
CREATE TABLE public.zigbee (
    time timestamptz, device text, temperature double precision, PRIMARY KEY (time, device)
);
CREATE TABLE public.ebusd_poll (
    time timestamptz, field text, value double precision, PRIMARY KEY (time, field)
);
CREATE TABLE public.ebusd_poll_text (time timestamptz,field text,value text);
CREATE TABLE public.multical(time timestamptz,dhw_volume_v1 double precision);
CREATE TABLE public.adaptive_heating_mvp (time timestamptz, mode text, action text);
SELECT create_hypertable('heatpump', 'time');
SELECT create_hypertable('emonth', 'time');
SELECT create_hypertable('zigbee', 'time');
SELECT create_hypertable('ebusd_poll', 'time');
SELECT create_hypertable('adaptive_heating_mvp', 'time');

-- The Oct 27, 2024 London fall-back repeats an hour. Both folds are night.
INSERT INTO emonth VALUES
    ('2024-10-27 00:01Z', 19), ('2024-10-27 01:01Z', 20),
    ('2024-10-27 07:01Z', 22), ('2024-10-27 23:00Z', 19),
    ('2024-10-28 07:02Z', 20.8), ('2024-10-28 07:04Z', 'NaN');
INSERT INTO zigbee VALUES
    ('2024-10-28 07:00Z', 'aldora_temp_humid', 18),
    ('2024-10-28 07:01Z', 'other_temp_humid', 32),
    ('2024-10-28 07:03Z', 'aldora_temp_humid', 24);
INSERT INTO ebusd_poll VALUES
    ('2024-10-28 07:00Z', 'OutsideTemp', 6),
    ('2024-10-28 07:00:30Z', 'BuildingCircuitFlow', 901),
    ('2024-10-28 07:00:40Z', 'BuildingCircuitFlow', 830),
    ('2024-10-28 07:01Z', 'BuildingCircuitFlow', 900),
    ('2024-10-28 07:03Z', 'BuildingCircuitFlow', 'Infinity');
INSERT INTO adaptive_heating_mvp VALUES
    ('2024-10-27 07:01Z', 'observe', 'hold'),
    ('2024-10-28 07:01Z', 'active', 'hold');
INSERT INTO ebusd_poll_text VALUES
    ('2024-10-28 07:01Z','Statuscode','Warm_Water_Compressor_active'),
    ('2024-10-28 07:03Z','Statuscode','Heating_Compressor_active');
INSERT INTO multical VALUES
    ('2024-10-28 07:00Z',100),('2024-10-28 07:00:10Z',100),
    ('2024-10-28 07:00:20Z',110),('2024-10-28 07:03Z',200);
INSERT INTO heatpump VALUES
    ('2024-10-27 00:00Z', 90), ('2024-10-27 00:00:30Z', 90.1),
    ('2024-10-27 00:01Z', 90.1),
    ('2024-10-27 23:59:59Z', 91), ('2024-10-28 00:00:00Z', 95),
    ('2024-10-28 00:05Z', 100), -- exact Vaillant end: unverified
    ('2024-10-28 06:59:59Z', 110),
    ('2024-10-28 07:00Z', 111), ('2024-10-28 07:00:30Z', 111.1),
    ('2024-10-28 07:01Z', 0.1), ('2024-10-28 07:01:30Z', 0.2),
    ('2024-10-28 07:01:45Z', 'NaN'), ('2024-10-28 07:02Z', 1),
    ('2024-10-28 07:04Z', 4), ('2024-10-28 07:04:30Z', 4.1),
    ('2024-10-28 07:05Z', 80); -- exact report end: excluded
SQL

env -u TIMESCALEDB_CONNINFO bash "$root/scripts/pilot-trial.sh" install >/dev/null
cli report >"$tmp/empty"
has "$tmp/empty" 'Recorded attribution windows'
if grep -Eq 'vaillant|adaptive\|' "$tmp/empty"; then
    echo 'A fresh install must not seed a period' >&2
    exit 1
fi
reject open adaptive 2024-10-28T07:00:00Z 'Readback confirmed'
reject feedback too-early 2024-10-28T06:00:00Z
reject start vaillant 2024-10-27T00:00:00 'Missing timezone'
reject start vaillant 2024-10-27T00:00:00Z ' '
reject start vaillant 2999-01-01T00:00:00Z 'Future'
cli start vaillant 2024-10-27T01:00:00+01:00 "VRC's baseline verified" >/dev/null
reject start adaptive 2024-10-27T00:00:00Z 'Conflict'
reject open adaptive 2024-10-28T07:00:00Z 'Against an open period'
reject close 2024-10-27T00:00:00Z 'Zero length'
cli close 2024-10-28T00:05:00Z 'Last verified VRC ownership' >/dev/null
reject open adaptive 2024-10-28T00:04:59Z 'Overlaps predecessor'
cli feedback gap 2024-10-28T00:05:00Z >/dev/null
cli open adaptive 2024-10-28T07:00:00Z 'Adaptive actuation verified' >/dev/null
cli feedback adaptive-start 2024-10-28T07:00:00Z 'Felt cold' >/dev/null
note="Felt cold'); SELECT 1; --"
cli feedback within 2024-10-28T07:02:00Z "$note" >/dev/null
cli feedback within 2024-10-28T07:02:00Z "$note" >/dev/null
reject feedback within 2024-10-28T07:02:00Z 'Different observation'
reject feedback future 2999-01-01T00:00:00Z
reject feedback 'invalid ID' 2024-10-28T07:02:00Z
reject feedback control 2024-10-28T07:02:00Z $'line\nline'

# Retry compares the normalized room, absolute observation time, person and sensation.
hot=$(cli feedback hot 2024-10-28T07:02:30Z Carol $'\u00a0Study  ' too_hot)
retry=$(cli feedback hot 2024-10-28T08:02:30+01:00 Carol Study too_hot)
[[ "$hot" == "$retry" ]]
has <(printf '%s\n' "$hot") 'hot|2024-10-28 07:02:30+00|Carol|Study|too_hot|'
reject feedback hot 2024-10-28T07:02:30Z Jack Study too_hot
reject feedback hot 2024-10-28T07:02:30Z Carol Office too_hot
reject feedback hot 2024-10-28T07:02:30Z Carol Study too_cold
reject feedback hot 2024-10-28T07:02:31Z Carol Study too_hot
reject feedback hot 2024-10-28T07:02:30Z
reject feedback within 2024-10-28T07:02:00Z Aldora Aldora too_cold
reject feedback bad-person 2024-10-28T07:02:00Z carol Study too_hot
reject feedback bad-sensation 2024-10-28T07:02:00Z Carol Study hot
reject feedback blank-room 2024-10-28T07:02:00Z Carol $' \t\u00a0' too_hot
reject feedback long-room 2024-10-28T07:02:00Z Carol "$(printf '%081d' 0)" too_hot
reject feedback control-room 2024-10-28T07:02:00Z Carol $'Study\nRoom' too_hot
cli feedback aldora-room 2024-10-28T07:01:00Z Sterling aldora too_cold >/dev/null
ok=$(cli feedback explicit-ok 2024-10-28T07:03:00Z Jack ' Study ' ok)
[[ "$ok" == "$(cli feedback explicit-ok 2024-10-28T07:03:00Z Jack Study ok)" ]]
has <(printf '%s\n' "$ok") 'explicit-ok|2024-10-28 07:03:00+00|Jack|Study|ok|'
reject feedback explicit-ok 2024-10-28T07:03:00Z Jack Study too_hot
reject feedback uppercase-ok 2024-10-28T07:03:00Z Jack Study OK

# Exact retries after switching must not alter the active or historical periods.
cli start vaillant 2024-10-27T00:00:00Z "VRC's baseline verified" >/dev/null
cli close 2024-10-28T00:05:00Z 'Last verified VRC ownership' >/dev/null
cli open adaptive 2024-10-28T07:00:00Z 'Adaptive actuation verified' >/dev/null
reject start vaillant 2024-10-26T00:00:00Z 'Different singleton'
reject close 2024-10-28T00:05:00Z 'Different end evidence'
cli install >/dev/null
reject report 2024-10-28T07:05:00Z 2024-10-28T07:00:00Z
reject latest 2999-01-01T00:00:00Z

p -q <<'SQL'
DO $$
BEGIN
    IF (SELECT count(*) FROM pilot_trial.trial) <> 1 OR
       (SELECT count(*) FROM pilot_trial.period) <> 2 OR
       (SELECT count(*) FROM pilot_trial.aldora_cold_feedback) <> 6 THEN
        RAISE EXCEPTION 'Unexpected ledger counts after retries';
    END IF;
    BEGIN
        INSERT INTO pilot_trial.period (started_at, mode, start_evidence)
        VALUES ('2024-10-28 07:30Z', 'vaillant', 'Overlap');
        RAISE EXCEPTION 'Overlap was not rejected at table boundary';
    EXCEPTION WHEN exclusion_violation THEN NULL;
    END;
END $$;
SQL

cli latest 2024-10-27T00:00:00Z >"$tmp/latest-before"
has "$tmp/latest-before" 'adaptive decision|—|—|—|missing'
# No feedback rows before the first submission; the heading is not an implicit ok.
if grep -Eq '\|(too_hot|too_cold|ok)\|' "$tmp/latest-before"; then
    echo 'Unexpected comfort observation before any feedback' >&2; exit 1
fi
cli latest 2024-10-28T06:59:59Z >"$tmp/latest-gap"
has "$tmp/latest-gap" '|unverified|unverified|'
has "$tmp/latest-gap" 'adaptive decision|2024-10-27 07:01:00+00|23:58:59|{"mode": "observe", "action": "hold"}|stale'
cli latest 2024-10-28T07:00:00Z >"$tmp/latest-adaptive"
has "$tmp/latest-adaptive" '|adaptive|carryover|'
has "$tmp/latest-adaptive" 'Aldora C|2024-10-28 07:00:00+00|00:00:00|18|recent'
has "$tmp/latest-adaptive" 'adaptive-start|Aldora|—|too_cold|2024-10-28 07:00:00+00|'
cli latest 2024-10-28T07:02:59Z >"$tmp/latest-hot"
has "$tmp/latest-hot" 'hot|Carol|Study|too_hot|2024-10-28 07:02:30+00|'
cli latest 2024-10-28T07:03:00Z >"$tmp/latest-ok"
has "$tmp/latest-ok" 'explicit-ok|Jack|Study|ok|2024-10-28 07:03:00+00|'
cli report 2024-10-27T00:00:00Z 2024-10-28T07:05:00Z >"$tmp/report"
has "$tmp/report" '2024-10-28 00:05:00+00|2024-10-28 07:00:00+00|unverified|'
has "$tmp/report" '|vaillant|carryover|2024-10-27 00:00:00+00|2024-10-28 00:00:00+00|24.00|0.100|0.1|0|'
has "$tmp/report" '|vaillant|post_carryover|2024-10-28 00:00:00+00|2024-10-28 00:05:00+00|0.08|—|0.0|—|5|0|—|0|—|'
has "$tmp/report" '|vaillant|carryover|day|960|1|959|22.00|22.00|0|1'
has "$tmp/report" '|vaillant|carryover|night|480|3|477|19.33|19.00|2|—'
has "$tmp/report" '|adaptive|carryover|2024-10-28 07:00:00+00|2024-10-28 07:05:00+00|0.08|0.300|30.0|1|5|1|6.00|2|1|2|21.00|1|2024-10-28 07:01:00+00|4.0|see timestamps and coverage|3|1|1'
has "$tmp/report" '|adaptive|carryover|day|5|1|4|20.80|20.80|0|0'
has "$tmp/report" 'gap|Aldora|—|too_cold|2024-10-28 00:05:00+00|'
has "$tmp/report" '|unverified|unverified|—|—|—|'
has <(grep '^within|' "$tmp/report") "|adaptive|carryover|2024-10-28 07:00:00+00|—|—|$note"
has <(grep '^hot|' "$tmp/report") '|adaptive|carryover|2024-10-28 07:00:00+00|—|—|'
has "$tmp/report" 'explicit-ok|Jack|Study|ok|2024-10-28 07:03:00+00|'
has <(grep '^explicit-ok|' "$tmp/report") '|adaptive|carryover|2024-10-28 07:00:00+00|—|—|'
has <(grep '^aldora-room|' "$tmp/report") '|adaptive|carryover|2024-10-28 07:00:00+00|2024-10-28 07:00:00+00|18|'

has "$tmp/report" '|adaptive|carryover|2|0|1|10.0|2|1'

# A measured zero with coverage must not be displayed as missing.
cli report 2024-10-27T00:00:30Z 2024-10-27T00:01:01Z >"$tmp/zero"
has "$tmp/zero" '|vaillant|carryover|2024-10-27 00:00:30+00|2024-10-27 00:01:01+00|0.01|0.000|96.8|0|'
has "$tmp/zero" '|see timestamps and coverage|0|0|0'

cli report 2024-10-28T00:05:00Z 2024-10-28T07:00:00Z >"$tmp/gap-only"
has "$tmp/gap-only" 'gap|Aldora|—|too_cold|2024-10-28 00:05:00+00|'
if grep -Eq '(vaillant|adaptive)\|(carryover|post_carryover)\|' "$tmp/gap-only"; then
    echo 'Unverified window must not yield verified metrics or feedback attribution' >&2
    exit 1
fi

# An exact handover has no unverified interval, and attribution switches at the boundary.
cli close 2024-10-28T07:05:00Z 'Adaptive period ended' >/dev/null
cli open vaillant 2024-10-28T07:05:00Z 'Immediate verified fallback' >/dev/null
cli latest 2024-10-28T07:05:00Z >"$tmp/adjacent"
has "$tmp/adjacent" '|vaillant|carryover|2024-10-28 07:05:00+00|'
# Both folds of the repeated hour are sampled as London night.
cli report 2024-10-27T00:00:00Z 2024-10-27T07:00:00Z >"$tmp/dst"
has "$tmp/dst" '|vaillant|carryover|night|420|2|418|19.50|19.00|1|—'

p -qAt -c "select pilot_trial.finish('2024-10-28 07:15Z','Temporal test fixture');" >/dev/null
reject open adaptive 2024-10-28T07:30:00Z 'After finish'
cli latest 2024-10-28T07:16:00Z > "$tmp/ended"
has "$tmp/ended" '|ended|'
# Rehearse the upgrade and rerun in a different disposable database.
p -q -c 'CREATE DATABASE legacy' >/dev/null
p -d legacy -q <"$root/scripts/fixtures/pilot-trial/pre-comfort.sql"
for _ in 1 2; do
    p -d legacy -q <"$root/deploy/pilot-trial/install.sql" >/dev/null
    p -d legacy -q <<'SQL'
DO $$
DECLARE
    saved pilot_trial.aldora_cold_feedback;
BEGIN
    SELECT * INTO STRICT saved
    FROM pilot_trial.record_aldora_cold('historical', '2024-10-27 13:00Z', 'Original note');
    IF (saved.observed_at, saved.note, saved.recorded_at, saved.person, saved.room, saved.sensation, saved.trial)
        IS DISTINCT FROM ('2024-10-27 13:00Z'::timestamptz, 'Original note',
            '2024-10-27 15:00Z'::timestamptz, 'Aldora', NULL::text, 'too_cold', true)
        OR (SELECT count(*) FROM pilot_trial.feedback_attribution) <> 1 THEN
        RAISE EXCEPTION 'Upgrade or retry changed historical evidence';
    END IF;
END $$;
SQL
done
# The pre-comfort rehearsal cannot catch an old inline CHECK left in place.
# Start with the deployed comfort DDL and prove it rejects ok before upgrading.
p -q -c 'CREATE DATABASE deployed_comfort' >/dev/null
p -d deployed_comfort -q <"$root/scripts/fixtures/pilot-trial/deployed-comfort.sql"
p -d deployed_comfort -q <<'SQL'
DO $$
DECLARE rejected_by text;
BEGIN
    INSERT INTO pilot_trial.aldora_cold_feedback (observation_id, observed_at, person, room, sensation)
    VALUES ('upgrade-ok', '2024-10-27 14:30Z', 'Jack', 'Study', 'ok');
    RAISE EXCEPTION 'Deployed comfort schema unexpectedly accepted ok';
EXCEPTION WHEN check_violation THEN
    GET STACKED DIAGNOSTICS rejected_by = CONSTRAINT_NAME;
    IF rejected_by <> 'aldora_cold_feedback_check' THEN RAISE; END IF;
END $$;
CREATE TABLE original_feedback AS SELECT * FROM pilot_trial.aldora_cold_feedback;
SQL
for _ in 1 2; do
    p -d deployed_comfort -q <"$root/deploy/pilot-trial/install.sql" >/dev/null
    p -d deployed_comfort -q <<'SQL'
DO $$
DECLARE invalid record;
BEGIN
    IF EXISTS (
        SELECT * FROM original_feedback
        EXCEPT ALL
        SELECT * FROM pilot_trial.aldora_cold_feedback
    ) THEN
        RAISE EXCEPTION 'Upgrade changed or lost existing comfort observations';
    END IF;

    PERFORM pilot_trial.record_feedback('upgrade-ok', '2024-10-27 14:30Z', 'Jack', 'Study', 'ok');
    IF (SELECT sensation FROM pilot_trial.feedback_attribution WHERE observation_id = 'upgrade-ok')
        IS DISTINCT FROM 'ok' OR (SELECT count(*) FROM pilot_trial.aldora_cold_feedback) <> 4 THEN
        RAISE EXCEPTION 'Upgrade or rerun failed to retain exactly one ok observation';
    END IF;

    FOR invalid IN SELECT * FROM (VALUES
        ('Aldora', NULL, 'ok'),
        ('Aldora', NULL, 'too_hot'),
        ('Jack', NULL, 'too_cold'),
        ('Jack', 'Study', 'warm'),
        ('Unknown', 'Study', 'ok'),
        ('Jack', '', 'ok')
    ) AS cases(person, room, sensation) LOOP
        BEGIN
            INSERT INTO pilot_trial.aldora_cold_feedback (observation_id, observed_at, person, room, sensation)
            VALUES ('invalid-upgrade', '2024-10-27 14:30Z', invalid.person, invalid.room, invalid.sensation);
            RAISE EXCEPTION 'Upgrade weakened ledger validation: %', invalid;
        EXCEPTION WHEN check_violation THEN NULL;
        END;
    END LOOP;
END $$;
SQL
done
echo 'Pilot trial integration checks passed (disposable TimescaleDB).'
