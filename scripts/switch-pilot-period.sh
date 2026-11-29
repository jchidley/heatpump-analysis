#!/usr/bin/env bash
# The controller owns the plant transition AND ledger. Do not split those steps
# between this CLI, the phone or manual SQL. Never retry an ambiguous POST.
set -euo pipefail
case "${1-}" in
    preview) path=mode/heating_preview ;;
    adaptive) path=mode/heating_trial ;;
    vaillant) path=handback ;;
    *) echo "usage: bash $0 preview|adaptive|vaillant" >&2; exit 2 ;;
esac
curl --noproxy '*' --fail-with-body --silent --show-error --max-time 150 \
    --request POST "http://127.0.0.1:3031/$path"
printf '\n'
