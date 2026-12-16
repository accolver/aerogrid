#!/usr/bin/env bash
# Run on the hosted Mac; no Accessibility or desktop access required.
set -euo pipefail
[[ $(uname -s) == Darwin ]]
work=$(mktemp -d "${TMPDIR:-/tmp}/aerogrid-wal.XXXXXXXX")
volume="$work/volume"
mkdir "$volume"
cleanup() {
    if [[ $(stat -f %d "$volume") != "$(stat -f %d "$work")" ]]; then
        hdiutil detach "$volume" || return 1
    fi
    rmdir "$volume"
    rm -f "$work/result"
    rm -f "$work/journal.dmg"
    rmdir "$work"
}
trap cleanup EXIT
hdiutil create -size 32m -fs HFS+ -volname AeroGridTest "$work/journal.dmg"
hdiutil attach -owners on -nobrowse -mountpoint "$volume" "$work/journal.dmg"
python3 - "$volume" <<'PY'
from pathlib import Path
import shutil
import sys

root = Path(sys.argv[1])
mib = 1024 * 1024
total, _, free = shutil.disk_usage(root)
if root.stat().st_dev == root.parent.stat().st_dev or not 4*mib < free <= total <= 32*mib:
    raise SystemExit("expected a fresh, isolated 32 MiB test volume")
with (root / "filler").open("xb") as f:
    for _ in range(free // mib - 3):
        f.write(b"x" * mib)
if not mib < shutil.disk_usage(root).free < 8*mib:
    raise SystemExit("unexpected free space on test volume")
PY
AEROGRID_TEST_VOLUME="$volume" cargo test --locked -p aero-daemon --lib \
    wal::tests::disk_wal_exhaustion_and_retry -- --exact --nocapture | tee "$work/result"
grep -q 'verified ENOSPC, journal preservation and retry' "$work/result"
