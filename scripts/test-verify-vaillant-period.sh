#!/usr/bin/env bash
# Local read-back contract tests. No network access, live bus or DB.
set -euo pipefail
script=$(cd "$(dirname "$0")" && pwd)/verify-vaillant-period.sh
d=$(mktemp -d); trap 'rm -rf "$d"' EXIT
mkdir "$d/bin"
export XDG_STATE_HOME="$d/state" LOG="$d/log" TEST_CASE=normal
cat > "$d/bin/curl" <<'MOCK'
#!/usr/bin/env bash
mode=disabled; handback=false; ledger=false
case "$TEST_CASE" in
    active) mode=heating_trial ;;
    pending) handback=true ;;
    gap) ledger=true ;;
esac
printf '{"mode":"%s","target_flow_c":null,"handback_pending":%s,"ledger_close_pending":%s}\n' "$mode" "$handback" "$ledger"
MOCK
cat > "$d/bin/docker" <<'MOCK'
#!/usr/bin/env bash
[[ "$*" == "exec ebusd ebusctl read -f -c 700 "* ]] || exit 1
reg=${!#}
echo "$reg" >> "$LOG"
case "$reg" in
    Hc1HeatCurve) echo 0.55 ;;
    Z1OpMode|HwcOpMode|HwcSFMode) echo auto ;;
    Z1DayTemp) echo 21 ;;
    Z1NightTemp) echo 19 ;;
    Hc1MinFlowTempDesired) echo 20 ;;
    HwcTempDesired) echo 45 ;;
    HwcTimer_Tuesday) case "$TEST_CASE" in
        drift) echo '13:00;16:00;22:00;-:-;-:-;-:-';;
        err) echo 'ERR: no signal';;
        *) echo '04:00;07:00;13:00;16:00;22:00;-:-';;
        esac ;;
    HwcTimer_*) echo '04:00;07:00;13:00;16:00;22:00;-:-';;
    *) exit 1 ;;
esac
MOCK
chmod +x "$d/bin/"{curl,docker}
export PATH="$d/bin:$PATH"
bash "$script" --save > "$d/out"
grep -q $'\tverified\tvaillant$' "$d/out"
[[ $(wc -l < "$LOG") == 15 ]]
cmp "$d/out" "$XDG_STATE_HOME"/adaptive-heating-mvp/period-readbacks/*-vaillant.tsv
for TEST_CASE in drift active pending gap err; do
    if bash "$script" --save > "$d/out" 2> "$d/err"; then echo "accepted $TEST_CASE" >&2; exit 1; fi
    [[ ! -s "$d/out" && -s "$d/err" ]]
done
[[ $(find "$XDG_STATE_HOME" -type f | wc -l) == 1 ]]
echo "Vaillant read-back: valid, drift, active, pending recovery and bus-error cases passed"
