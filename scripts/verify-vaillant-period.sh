#!/usr/bin/env bash
# Run on pi5data. Read-only plant preflight, not a mode-changing command.
# Stdout is evidence only on success. --save publishes exclusively completed
# snapshots under the operator state directory; no heating or DB writes.
set -euo pipefail
case "${1-}" in ""|--save) ;; *) echo "usage: bash $0 [--save]" >&2; exit 2;; esac
umask 077
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
stamp() { date -u +%FT%TZ; }
disabled() {
    local status
    status=$(curl -fsS --max-time 6 http://127.0.0.1:3031/status)
    [[ $status =~ \"mode\"[[:space:]]*:[[:space:]]*\"disabled\" && $status =~ \"target_flow_c\"[[:space:]]*:[[:space:]]*null &&
       $status =~ \"handback_pending\"[[:space:]]*:[[:space:]]*false &&
       $status =~ \"ledger_close_pending\"[[:space:]]*:[[:space:]]*false ]] || {
        echo "Cannot verify disabled controller with no target or pending recovery" >&2; return 1;
    }
    printf '%s\tstatus\t%s\n' "$(stamp)" "$status"
}
verify() {
    local reg=$1 expected=$2 reply=""
    for _ in 1 2 3; do
        if reply=$(timeout 7 docker exec ebusd ebusctl read -f -c 700 "$reg") && [[ -n $reply && $reply != ERR* ]]; then
            [[ $reply == "$expected" ]] || { printf '%s: expected %s, observed %s\n' "$reg" "$expected" "$reply" >&2; return 1; }
            printf '%s\t%s\t%s\n' "$(stamp)" "$reg" "$reply"
            return 0
        fi
        sleep 1
    done
    echo "No usable read-back for $reg" >&2; return 1
}
{
    disabled
    verify Z1OpMode auto
    verify Hc1HeatCurve 0.55
    verify Hc1MinFlowTempDesired 20
    verify Z1DayTemp 21
    verify Z1NightTemp 19
    verify HwcOpMode auto
    verify HwcSFMode auto
    verify HwcTempDesired 45
    for d in Monday Tuesday Wednesday Thursday Friday Saturday Sunday; do
        verify "HwcTimer_$d" '04:00;07:00;13:00;16:00;22:00;-:-'
    done
    disabled
    printf '%s\tverified\tvaillant\n' "$(stamp)"
} > "$tmp"
if [[ ${1-} == --save ]]; then
    dir="${XDG_STATE_HOME:-$HOME/.local/state}/adaptive-heating-mvp/period-readbacks"
    mkdir -p "$dir"
    dest="$dir/$(date -u +%Y%m%dT%H%M%S%NZ)-vaillant.tsv"
    # Publish atomically within destination filesystem.
    staged=$(mktemp "$dir/.staging.XXXXXXXX")
    trap 'rm -f "$tmp" "$staged"' EXIT
    cat "$tmp" > "$staged"
    ln "$staged" "$dest"
    printf '%s\n' "$dest" >&2
fi
cat "$tmp"
