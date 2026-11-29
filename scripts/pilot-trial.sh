#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'HELP'
Usage: bash scripts/pilot-trial.sh COMMAND
  install
  start MODE VERIFIED_FROM EVIDENCE    Create the single trial and its first period
  close VERIFIED_UNTIL EVIDENCE        End attribution (exclusive boundary)
  open MODE VERIFIED_FROM EVIDENCE     Start the next verified period after close
  finish                              End the study only after verified Vaillant hand-back
  feedback ID OBSERVED_AT PERSON ROOM SENSATION
                                        Record too_hot, too_cold, or ok (room 1–80 characters)
  feedback ID OBSERVED_AT [NOTE]       Legacy Aldora cold observation, room unknown
  latest [AT]                          Attribution and latest evidence as of AT
  report [FROM UNTIL]                   Compare recorded periods, excluding unverified gaps

MODE: vaillant or adaptive. Use YYYY-MM-DDTHH:MM:SS[.ffffff]Z or an explicit ±HH:MM.
Evidence is a brief readback/verification note. Use a stable feedback ID for retries.
PERSON: Jack, Carol, Elvina, Aldora, or Sterling (case-sensitive).
Do not include health or other personal details in free-text fields.
Connection: TIMESCALEDB_CONNINFO (local psql) or docker exec timescaledb (energy/energy).
No command changes controller state, service state, or telemetry.
HELP
}

die() { printf '%s\n' "$*" >&2; exit 2; }
timestamp() {
    local pattern='^[0-9]{4}-[0-9]{2}-[0-9]{2}T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\.[0-9]{1,6})?(Z|[+-]([01][0-9]|2[0-3]):[0-5][0-9])$'
    [[ $1 =~ $pattern ]] || die "Use an ISO timestamp with an explicit offset: $1"
}
mode() { [[ $1 == vaillant || $1 == adaptive ]] || die 'Mode must be vaillant or adaptive'; }

if [[ ${1:-} == --help || ${1:-} == -h ]]; then usage; exit; fi
if (( $# == 0 )); then usage >&2; exit 2; fi
command=$1; shift
sql_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../deploy/pilot-trial" && pwd)"

if [[ -v TIMESCALEDB_CONNINFO ]]; then
    [[ -n $TIMESCALEDB_CONNINFO ]] || die 'TIMESCALEDB_CONNINFO is set but empty'
    pg=(psql --dbname="$TIMESCALEDB_CONNINFO")
else
    pg=(docker exec -i timescaledb psql --username=energy --dbname=energy)
fi
pg+=(-X -w -v ON_ERROR_STOP=1 -P pager=off -P 'null=—' -f -)

case "$command" in
    install)
        (( $# == 0 )) || die 'install takes no arguments'
        "${pg[@]}" < "$sql_dir/install.sql"
        ;;
    start|open)
        (( $# == 3 )) || die "$command requires MODE VERIFIED_FROM EVIDENCE"
        mode "$1"; timestamp "$2"
        initial=false
        if [[ $command == start ]]; then initial=true; fi
        "${pg[@]}" -v mode="$1" -v at="$2" -v evidence="$3" -v initial="$initial" <<'SQL'
SET TIME ZONE 'UTC';
SELECT * FROM pilot_trial.open_period(:'mode', :'at', :'evidence', :'initial');
SQL
        ;;
    close)
        (( $# == 2 )) || die 'close requires VERIFIED_UNTIL EVIDENCE'
        timestamp "$1"
        "${pg[@]}" -v at="$1" -v evidence="$2" <<'SQL'
SET TIME ZONE 'UTC';
SELECT * FROM pilot_trial.close_period(:'at', :'evidence');
SQL
        ;;
    finish)
        (( $# == 0 )) || die 'finish takes no arguments; first return to Vaillant'
        # Does not command a handover. Fail rather than ending an adaptive period.
        evidence=$(bash "$(dirname "$0")/verify-vaillant-period.sh" --save)
        at=$(printf '%s\n' "$evidence" | awk -F '\t' '$2=="verified" && $3=="vaillant"{print $1}')
        timestamp "$at"
        "${pg[@]}" -v at="$at" <<'SQL'
SELECT pilot_trial.finish(:'at', 'Operator ended trial after verified Vaillant read-back');
SQL
        ;;
    feedback)
        (( $# == 5 || $# == 2 || $# == 3 )) ||
            die 'feedback requires ID OBSERVED_AT PERSON ROOM SENSATION (legacy: ID OBSERVED_AT [NOTE])'
        timestamp "$2"
        if (( $# == 5 )); then
            "${pg[@]}" -v id="$1" -v at="$2" -v person="$3" -v room="$4" -v sensation="$5" <<'SQL'
SET TIME ZONE 'UTC';
SELECT observation_id, observed_at, person, room, sensation, recorded_at
FROM pilot_trial.record_feedback(:'id', :'at', :'person', :'room', :'sensation');
SQL
        else
            "${pg[@]}" -v id="$1" -v at="$2" -v note="${3:-}" <<'SQL'
SET TIME ZONE 'UTC';
SELECT observation_id, observed_at, note, recorded_at, trial
FROM pilot_trial.record_aldora_cold(:'id', :'at', :'note');
SQL
        fi
        ;;
    latest)
        (( $# <= 1 )) || die 'latest takes at most one timestamp'
        if (( $# == 1 )); then timestamp "$1"; fi
        "${pg[@]}" -v at="${1:-}" < "$sql_dir/latest.sql"
        ;;
    report)
        (( $# == 0 || $# == 2 )) || die 'report takes either no arguments or FROM UNTIL'
        if (( $# == 2 )); then timestamp "$1"; timestamp "$2"; fi
        "${pg[@]}" -v from="${1:-}" -v until="${2:-}" < "$sql_dir/report.sql"
        ;;
    *) usage >&2; die "Unknown command: $command" ;;
esac
