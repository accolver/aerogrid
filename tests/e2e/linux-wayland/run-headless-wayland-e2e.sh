#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$ROOT_DIR"

echo "==> Checking GNOME Shell bridge JS syntax & unit tests"
node --check bridges/gnome-shell/protocol.js
node --check bridges/gnome-shell/compat.js
node --check bridges/gnome-shell/extension.js
node --test bridges/gnome-shell/test/protocol_and_compat.test.mjs
node --test tests/e2e/linux-wayland/kwin-retry.test.mjs
node --test tests/e2e/linux-wayland/test-rehide-trace.mjs
python3 -B tests/e2e/linux-wayland/test_rehide.py
node --test tests/e2e/linux-wayland/gestures.test.mjs
node --test tests/e2e/linux-wayland/kwin-restore.test.mjs

if command -v eslint >/dev/null 2>&1; then
    echo "==> Running eslint on bridges/gnome-shell"
    eslint --config tests/e2e/linux-wayland/eslint.config.mjs bridges/gnome-shell
else
    echo "==> eslint not installed; skipped"
fi

if command -v shexli >/dev/null 2>&1; then
    echo "==> Running GNOME shexli on bridges/gnome-shell"
    cargo build --locked --bin aerospaced
    staging=$(mktemp -d)
    trap 'rm -rf "$staging"' EXIT
    HOME="$staging" XDG_DATA_HOME="$staging/data" target/debug/aerospaced --install-bridge gnome
    shexli "$staging/data/gnome-shell/extensions/aerospace-rs@aerospace-rs.io"
else
    echo "==> shexli not installed; skipped"
fi

if command -v qmllint >/dev/null 2>&1; then
    echo "==> Running qmllint on bridges/kwin-plasma6/contents/ui/main.qml"
    qmllint bridges/kwin-plasma6/contents/ui/main.qml
elif command -v qmllint-qt6 >/dev/null 2>&1; then
    echo "==> Running qmllint-qt6 on bridges/kwin-plasma6/contents/ui/main.qml"
    qmllint-qt6 bridges/kwin-plasma6/contents/ui/main.qml
else
    echo "==> qmllint not installed; skipped"
fi

echo "==> Running live dbus-run-session Wayland integration tests"
dbus-run-session -- cargo test -p aero-backend-linux-wayland --test dbus_integration -- --nocapture

echo "==> Verifying zero forbidden dynamic library links on aerospaced"
cargo build --locked --bin aerospaced
if readelf -d target/debug/aerospaced | grep -E 'NEEDED.*(libxcb|libxkbcommon|libdbus-1|libpulse|libwayland-client)'; then
    echo "ERROR: aerospaced unexpectedly links a forbidden C windowing/D-Bus/audio library!" >&2
    exit 1
fi
echo "==> Linux Wayland headless E2E suite PASSED"
