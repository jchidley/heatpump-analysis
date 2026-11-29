#!/usr/bin/env bash
# Linux, local Podman, uv-managed Python, native glibc Rust binaries.
# bash scripts/test-pilot-phone.sh CONTROLLER HUB   (or CONTROLLER_BIN, HUB_BIN)
# --smoke checks the disposable infrastructure only; it never substitutes HTTP mocks.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
fixture=$root/scripts/fixtures/pilot-phone
mode=integration
mounts=()
if [[ $# == 1 && $1 == --smoke ]]; then
    mode=smoke
else
    [[ $# -le 2 ]] || exit 2
    for pair in "controller:${1:-${CONTROLLER_BIN:-}}" "hub:${2:-${HUB_BIN:-}}"; do
        bin=${pair#*:}
        [[ -f $bin && -x $bin ]] || { echo "Supply executable controller and hub paths (or --smoke)" >&2; exit 2; }
        mounts+=(-v "$(realpath "$bin"):/test/${pair%%:*}:ro")
    done
fi
py=$(uv python find --managed-python)
runtime=$(dirname "$(dirname "$(realpath "$py")")")
tmp=$(mktemp -d)
db='' app=''
p() { podman --remote=false "$@"; }
cleanup() {
    if [[ -n $app ]]; then p rm -ft 0 -v "$app" >/dev/null; fi
    if [[ -n $db ]]; then p rm -fv "$db" >/dev/null; fi
    rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# No ports published, host sockets, inherited creds, devices or host network.
db=$(p run -d --network none --http-proxy=false -e POSTGRES_USER=energy -e POSTGRES_DB=energy \
    -e POSTGRES_HOST_AUTH_METHOD=trust docker.io/timescale/timescaledb:2.17.2-pg16)
sql() { p exec -i "$db" psql -Xqw -v ON_ERROR_STOP=1 -U energy -d energy; }
for ((i=0;i<60;i++)); do
    if p exec "$db" pg_isready -qh 127.0.0.1 -U energy; then break; fi
    sleep 1
done
sql < "$root/deploy/pilot-trial/install.sql"
sql < "$fixture/seed.sql"

sed -e 's|/home/jack/.local/state/adaptive-heating-mvp/|/tmp/|g' \
    -e 's/^sample_every_seconds = .*/sample_every_seconds = 2/' \
    -e 's/^control_every_seconds = .*/control_every_seconds = 20/' \
    -e 's/^startup_grace_seconds = .*/startup_grace_seconds = 0/' \
    -e 's|^forecast_url = .*|forecast_url = "http://127.0.0.1:9/"|' \
    "$root/model/adaptive-heating-mvp.toml" > "$tmp/controller.toml"
app=$(p run -d --network "container:$db" --http-proxy=false --cap-drop=all \
    -v "$fixture:/fixture:ro" -v "$runtime:/runtime:ro" -v "$(command -v uv):/test/uv:ro" \
    -v "$tmp/controller.toml:/test/controller.toml:ro" -v "$fixture/hub.toml:/etc/z2m-hub.toml:ro" \
    -v "$root/data/canonical/thermal_geometry.json:/data/canonical/thermal_geometry.json:ro" \
    "${mounts[@]}" --env 'TIMESCALEDB_CONNINFO=host=127.0.0.1 dbname=energy user=energy' \
    --env PGPASSWORD=test --workdir / docker.io/library/archlinux:base sleep infinity)
[[ $(p exec "$app" ls /sys/class/net) == lo ]] || { echo "Unexpected network interface" >&2; exit 1; }
p exec -d "$app" sh -c 'exec /test/uv run --offline --no-project --python /runtime/bin/python3 python -I /fixture/bus.py >/tmp/bus.log 2>&1'
if [[ $mode == integration ]]; then
    p exec -d "$app" sh -c 'exec /test/controller --config /test/controller.toml run >/tmp/controller.log 2>&1'
    p exec -d "$app" sh -c 'exec /test/hub >/tmp/hub.log 2>&1'
fi
if ! uv run --offline --no-project --python "$py" python -I "$fixture/check.py" "$mode" "$db" "$app"; then
    p exec "$app" sh -c 'tail -n 50 /tmp/*.log /tmp/bus.jsonl' >&2 || :
    exit 1
fi
