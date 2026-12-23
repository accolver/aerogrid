#!/usr/bin/env bash
# Run the blocked-reload fixture with the test-only runtime cancellation observer.
set -euo pipefail
cd "$(dirname "$0")/../../.."
[[ $# == 1 && ( $1 == gnome || $1 == kde ) ]] || { echo "Usage: $0 gnome|kde" >&2; exit 2; }
cargo build --locked --bin aerogrid-daemon --bin aerogrid
probe=$(cargo test --locked -p aero-daemon --bin aerogrid-daemon --no-run --message-format=json |
    python3 -c 'import json, sys
path, = [m["executable"] for m in map(json.loads, sys.stdin)
         if m["reason"] == "compiler-artifact" and m["target"]["name"] == "aerogrid-daemon"
         and m["profile"]["test"] and m["executable"]]
print(path)')
AEROGRID_BLOCKED_RELOAD=1 AEROGRID_LOCK_PROBE="$probe" \
    bash tests/e2e/linux-wayland/run-compositor.sh "$1"
