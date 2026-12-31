#!/usr/bin/env bash
set -euo pipefail
if [[ $(uname -s) != Darwin || ${AEROGRID_DISPOSABLE_AQUA:-} != 1 ]]; then
    echo 'Requires a disposable macOS Aqua login (AEROGRID_DISPOSABLE_AQUA=1).' >&2
    echo 'AeroGrid will manage every eligible window in the session.' >&2
    exit 2
fi
cd "$(dirname "$0")/../../.."
out="${AEROGRID_E2E_APP_DIR:-$PWD/target/debug}"
app="$out/AeroGrid.app"
bin="$app/Contents/MacOS"
# Rebuilding ad-hoc signed binaries can invalidate TCC grants. Stage before granting.
for target in "$bin/aerogrid-watchdog" "$bin/aerogrid" "$bin/aerogrid-settings" "$app"; do
    codesign --verify --strict --verbose=2 "$target"
done
umask 077
mkdir -p "$HOME/.local/state"
work=$(mktemp -d "$HOME/.local/state/ag.XXXXXXXX")
cleanup() {
    if [[ $? == 0 ]]; then
        rm -rf "$work"
    else
        echo "Retained reports, logs and any recovery journal in $work" >&2
    fi
}
trap cleanup EXIT
mkdir "$work/run"
export AEROGRID_SOCKET="$work/run/s.sock"
if (( $(printf %s "$AEROGRID_SOCKET" | wc -c) > 103 )); then
    echo "Darwin socket path exceeds 103 bytes" >&2
    exit 2
fi
if [[ ( ${1:-} == --multi || ${1:-} == --multi-unplug ) && $# == 1 ]]; then
    scenario=multi
    if [[ $1 == --multi-unplug ]]; then scenario=unplug; fi
    bash tests/e2e/macos/build_fixture.sh "$work" --multi
    python3 -B "tests/e2e/macos/$scenario.py" "$work" "$bin" \
        "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" 2>&1 | tee "$work/test.log"
    exit 0
fi
bash tests/e2e/macos/build_fixture.sh "$work"
if [[ ${1:-} == --partial-replay ]]; then
    python3 -B tests/e2e/macos/partial_replay.py "$work" "$bin" \
        "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" 2>&1 | tee "$work/test.log"
    exit 0
elif [[ ${1:-} == --lifecycle ]]; then
    python3 -B tests/e2e/macos/lifecycle.py "$work" "$bin" \
        "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" 2>&1 | tee "$work/test.log"
    exit 0
elif [[ ${1:-} == --stalled-unhide ]]; then
    python3 -B tests/e2e/macos/stalled_unhide.py "$work" "$bin" \
        "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" 2>&1 | tee "$work/test.log"
    exit 0
elif [[ ${1:-} == --refused-restore ]]; then
    python3 -B tests/e2e/macos/refused_restore.py "$work" "$bin" \
        "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" 2>&1 | tee "$work/test.log"
    exit 0
elif [[ ${1:-} == --stress ]]; then
    python3 -B tests/e2e/macos/stress.py "$work" "$bin" \
        "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" 2>&1 | tee "$work/test.log"
    exit 0
elif [[ ${1:-} == --daily ]]; then
    python3 -B tests/e2e/macos/daily.py "$work" "$bin" \
        "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" 2>&1 | tee "$work/test.log"
    exit 0
elif (( $# )); then
    echo 'Usage: run_e2e.sh [--multi|--multi-unplug|--daily|--stress|--refused-restore|--stalled-unhide|--lifecycle|--partial-replay]' >&2
    exit 2
fi
python3 tests/e2e/desktop.py "$work" "$bin/AeroGridDaemon" "$bin/aerogrid" \
    "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" "$work/frames.json" \
    2>&1 | tee "$work/test.log"
