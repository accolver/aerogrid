#!/usr/bin/env bash
# Run only in an isolated headless Shell, never the caller's desktop.
set -euo pipefail
cd "$(dirname "$0")/../../.."
umask 077
if [[ $# == 0 ]]; then
    work=$(mktemp -d /tmp/aerogrid-gnome.XXXXXXXX)
    export HOME="$work/home" XDG_RUNTIME_DIR="$work/run" XDG_DATA_HOME="$work/data"
    export XDG_CONFIG_HOME="$work/config" XDG_CACHE_HOME="$work/cache" XDG_STATE_HOME="$work/state"
    mkdir "$HOME" "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME"
    unset DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS AEROSPACE_SOCKET WAYLAND_SOCKET
    export GSETTINGS_BACKEND=keyfile XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=GNOME
    export LIBGL_ALWAYS_SOFTWARE=1 GDK_BACKEND=wayland NO_AT_BRIDGE=1
    if timeout -k 10 120 dbus-run-session -- bash "$0" --private-session; then
        rm -rf "$work"
    else
        echo "GNOME test failed; diagnostics retained in $work" >&2
        tail -100 "$work/run/shell.log" >&2 || true
        exit 1
    fi
    exit
fi
[[ $1 == --private-session && $XDG_RUNTIME_DIR == /tmp/aerogrid-gnome.*/run ]]
bin="$PWD/target/debug"
export AEROSPACE_SOCKET="$XDG_RUNTIME_DIR/aerospace-rs/s.sock"
"$bin/aerospaced" --install-bridge gnome
observer="$XDG_DATA_HOME/gnome-shell/extensions/observer@aerogrid.test"
mkdir "$observer"
cp tests/e2e/linux-wayland/observer.js "$observer/extension.js"
cat > "$observer/metadata.json" <<'EOF'
{"uuid":"observer@aerogrid.test","name":"AeroGrid test observer","description":"Observe fixture frames","shell-version":["46","47","48","49","50","51"]}
EOF
gsettings set org.gnome.shell enabled-extensions "['aerospace-rs@aerospace-rs.io', 'observer@aerogrid.test']"
gsettings set org.gnome.desktop.interface enable-animations false
gnome-shell --version
gnome-shell --wayland --headless --virtual-monitor 1280x800 --wayland-display aerogrid-test \
    >"$XDG_RUNTIME_DIR/shell.log" 2>&1 &
shell_pid=$!
trap 'kill "$shell_pid" 2>/dev/null || true' EXIT
export WAYLAND_DISPLAY=aerogrid-test
for ((i=0; i<200; i++)); do
    kill -0 "$shell_pid"
    if [[ -s $XDG_RUNTIME_DIR/frames.json && -S $XDG_RUNTIME_DIR/$WAYLAND_DISPLAY ]] &&
        gdbus introspect --session --dest org.gnome.Shell --object-path /org/aerospace_rs/GnomeBridge |
            grep -q 'org.aerospace_rs.GnomeBridge'; then
        exec_ready=1
        break
    fi
    sleep 0.1
done
[[ ${exec_ready:-0} == 1 ]] || { echo 'Shell extensions did not become ready' >&2; exit 1; }
/usr/bin/python3 tests/e2e/desktop.py "$XDG_RUNTIME_DIR" "$bin/aerospaced" "$bin/aerospace" \
    /usr/bin/python3 tests/e2e/linux-wayland/fixture.py
