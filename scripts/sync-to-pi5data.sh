#!/bin/bash
# Sync adaptive-heating-mvp sources to pi5data for native build.
# Dev on laptop (fast cargo check), build release on pi5data (correct glibc).
set -euo pipefail

LOCAL_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REMOTE="pi5data"
REMOTE_DIR="/home/jack/adaptive-heating-mvp"
echo "=== Syncing sources to ${REMOTE}:${REMOTE_DIR} ==="

ssh "${REMOTE}" "mkdir -p ${REMOTE_DIR}/src/bin/pilot ${REMOTE_DIR}/src/thermal"

# Controller binary source
scp "${LOCAL_ROOT}/src/bin/adaptive-heating-mvp.rs" \
    "${REMOTE}:${REMOTE_DIR}/src/bin/adaptive-heating-mvp.rs"

scp "${LOCAL_ROOT}/src/bin/pilot/"*.rs "${REMOTE}:${REMOTE_DIR}/src/bin/pilot/"

# Thermal library modules
scp "${LOCAL_ROOT}"/src/thermal/*.rs "${REMOTE}:${REMOTE_DIR}/src/thermal/"

# lib.rs (re-exports thermal + octopus_tariff modules)
scp "${LOCAL_ROOT}/src/lib.rs" "${REMOTE}:${REMOTE_DIR}/src/lib.rs"

# thermal.rs (module declaration)
scp "${LOCAL_ROOT}/src/thermal.rs" "${REMOTE}:${REMOTE_DIR}/src/thermal.rs"

# octopus_tariff.rs — thin re-export of the shared octopus-tariff crate
scp "${LOCAL_ROOT}/src/octopus_tariff.rs" "${REMOTE}:${REMOTE_DIR}/src/octopus_tariff.rs"

# The installed manifest, dependencies, model data, configuration and state
# belong to the Pi installation. Any changes to them require separate review.
echo "Controller sources copied. No build, restart or mode change performed."
