#!/usr/bin/env bash
# Run only in an isolated headless Shell, never the caller's desktop.
set -euo pipefail
cd "$(dirname "$0")/../../.."
umask 077
unset AEROGRID_LOADED_TIMINGS AEROGRID_GNOME_CHORD_TIMINGS AEROGRID_KWIN_SERVICE_TIMINGS
case "${AEROGRID_KWIN_LOADED_SERVICE-0}" in
    0|1) ;;
    *) echo 'AEROGRID_KWIN_LOADED_SERVICE must be 0 or 1' >&2; exit 2 ;;
esac
case "${AEROGRID_GNOME_LOADED_CHORDS:-0}" in
    0|1) ;;
    *) echo 'AEROGRID_GNOME_LOADED_CHORDS must be 0 or 1' >&2; exit 2 ;;
esac
case "${AEROGRID_MEASURE_LOADED:-0}" in
    0|1) ;;
    *) echo 'AEROGRID_MEASURE_LOADED must be 0 or 1' >&2; exit 2 ;;
esac
reject_experimental_overrides() {
    local var
    for var in $(compgen -v AEROGRID_EXPERIMENTAL_ || true); do
        [[ -z ${!var} || ${!var} == 0 ]] || {
            echo "Experimental override $var is forbidden with $1" >&2
            exit 2
        }
    done
}
service=${AEROGRID_KWIN_LOADED_SERVICE:-0}
if [[ $service == 1 ]]; then
    [[ ${1:-} == kde && ${AEROGRID_GNOME_LOADED_CHORDS:-0} == 0 &&
        ${AEROGRID_KWIN_SHORTCUT:-0} == 0 && ${AEROGRID_KWIN_PRIORITY:-0} == 0 &&
        ${AEROGRID_KWIN_RELOAD:-0} == 0 ]] || {
        echo 'AEROGRID_KWIN_LOADED_SERVICE=1 requires the private kde loaded runner alone' >&2
        exit 2
    }
    unset KDE_FULL_SESSION KDE_SESSION_VERSION KDE_SESSION_UID XDG_CONFIG_DIRS
fi
if [[ ${AEROGRID_GNOME_LOADED_CHORDS:-0} == 1 || $service == 1 ]]; then
    [[ ( ${1:-} == gnome || $service == 1 ) && ${AEROGRID_BUDGETS:-0} == loaded &&
        ${AEROGRID_TOOLKIT:-gtk} == gtk && ${AEROGRID_MODAL:-0} == 0 &&
        ${AEROGRID_GESTURES:-0} == 0 && ${AEROGRID_MIXED:-0} == 0 &&
        ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 && ${AEROGRID_KWIN_EXISTING:-0} == 0 &&
        ${AEROGRID_GNOME_WAL_COLLISION:-0} == 0 ]] || {
        echo 'Loaded shortcuts require the matching compositor with AEROGRID_BUDGETS=loaded and GTK alone' >&2
        exit 2
    }
    reject_experimental_overrides 'loaded shortcuts'
    export AEROGRID_GNOME_TRACE=0 AEROGRID_GNOME_WAL_TIMINGS=0 AEROGRID_X11_WAL_TIMINGS=0
fi
if [[ ${AEROGRID_MEASURE_LOADED:-0} == 1 ]]; then
    [[ ${AEROGRID_BUDGETS:-0} == loaded && ${AEROGRID_MODAL:-0} == 0 &&
        ${AEROGRID_GNOME_WAL_COLLISION:-0} == 0 ]] || {
        echo 'AEROGRID_MEASURE_LOADED=1 requires AEROGRID_BUDGETS=loaded alone' >&2
        exit 2
    }
    reject_experimental_overrides AEROGRID_MEASURE_LOADED=1
    export AEROGRID_GNOME_TRACE=0 AEROGRID_GNOME_WAL_TIMINGS=0 AEROGRID_X11_WAL_TIMINGS=0
fi
case "${1:-}" in
    gnome) export XDG_CURRENT_DESKTOP=GNOME ;;
    kde) export XDG_CURRENT_DESKTOP=KDE ;;
    *) echo "Usage: $0 gnome|kde" >&2; exit 2 ;;
esac
case "${AEROGRID_TOOLKIT:-gtk}" in
    gtk) fixture=fixture.py ;;
    qt) fixture=qt_fixture.py ;;
    *) echo "AEROGRID_TOOLKIT must be gtk or qt" >&2; exit 2 ;;
esac
bin="$PWD/target/debug"
limit=120
width=1280
if [[ ${AEROGRID_BUDGETS:-0} != 0 ]]; then
    [[ ( $AEROGRID_BUDGETS == 1 || $AEROGRID_BUDGETS == loaded || $AEROGRID_BUDGETS == loaded-live ) &&
        $fixture == fixture.py && ${AEROGRID_MODAL:-0} == 0 && ${AEROGRID_MIXED:-0} == 0 &&
        ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 && ${AEROGRID_GESTURES:-0} == 0 &&
        ${AEROGRID_KWIN_EXISTING:-0} == 0 && ${AEROGRID_GNOME_WAL_COLLISION:-0} == 0 ]] || {
        echo 'Set AEROGRID_BUDGETS=1, loaded or loaded-live alone with the GTK fixture' >&2
        exit 2
    }
    bin="$PWD/target/release"
    limit=240
    if [[ $AEROGRID_BUDGETS == loaded* ]]; then
        width=8016
        limit=360
        if [[ ${AEROGRID_GNOME_LOADED_CHORDS:-0} == 1 || $service == 1 ]]; then
            limit=480
        fi
    fi
fi
if [[ $# == 1 ]]; then
    work=$(mktemp -d /tmp/aerogrid-test.XXXXXXXX)
    export HOME="$work/home" XDG_RUNTIME_DIR="$work/run" XDG_DATA_HOME="$work/data"
    export XDG_CONFIG_HOME="$work/config" XDG_CACHE_HOME="$work/cache" XDG_STATE_HOME="$work/state"
    mkdir "$HOME" "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME"
    unset DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS AEROSPACE_SOCKET WAYLAND_SOCKET
    unset XAUTHORITY SESSION_MANAGER XDG_SESSION_ID XDG_SEAT XDG_VTNR DBUS_SYSTEM_BUS_ADDRESS
    unset DBUS_STARTER_ADDRESS DBUS_STARTER_BUS_TYPE AT_SPI_BUS_ADDRESS GNOME_DESKTOP_SESSION_ID
    export GSETTINGS_BACKEND=keyfile XDG_SESSION_TYPE=wayland
    export LIBGL_ALWAYS_SOFTWARE=1 GDK_BACKEND=wayland NO_AT_BRIDGE=1
    if timeout -k 10 "$limit" dbus-run-session -- bash tests/e2e/linux-wayland/run-compositor.sh "$1" --private-session; then
        if [[ $1 == gnome && ${AEROGRID_GNOME_TRACE:-1} == keep && -d ${AEROGRID_DIAGNOSTICS:-} ]]; then
            cp "$work/run/rehide-live.json" "$AEROGRID_DIAGNOSTICS/" || true
        fi
        rm -rf "$work"
    else
        echo "$1 test failed; diagnostics retained in $work" >&2
        if [[ $service == 1 ]]; then
            if [[ -d ${AEROGRID_DIAGNOSTICS:-/diagnostics} && -f $work/run/budget-checkpoints.json ]]; then
                cp "$work/run/budget-checkpoints.json" "${AEROGRID_DIAGNOSTICS:-/diagnostics}/"
            fi
            exit 1
        fi
        grep -v 'AG-FRAMES:' "$work/run/shell.log" | uniq | tail -100 >&2 || true
        tail -2 "$work/run/shell.log" >&2 || true
        if [[ -s $work/run/frames.json ]]; then cat "$work/run/frames.json" >&2; fi
        diagnostics=${AEROGRID_DIAGNOSTICS:-/diagnostics}
        if [[ -d $diagnostics ]]; then
            find "$work/run" -maxdepth 1 -type f ! -name loaded-timings.json -exec cp '{}' "$diagnostics/" \;
        fi
        exit 1
    fi
    exit
fi
[[ $2 == --private-session && $XDG_RUNTIME_DIR == /tmp/aerogrid-test.*/run ]]
if [[ ${AEROGRID_GNOME_LOADED_CHORDS:-0} == 1 || $service == 1 ]]; then
    root=${XDG_RUNTIME_DIR%/run}
    [[ ( $1 == gnome || $service == 1 ) && $fixture == fixture.py && ${AEROGRID_BUDGETS:-0} == loaded &&
        ${AEROGRID_MODAL:-0} == 0 && ${AEROGRID_GESTURES:-0} == 0 &&
        ${AEROGRID_MIXED:-0} == 0 && ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 &&
        ${AEROGRID_KWIN_EXISTING:-0} == 0 && ${AEROGRID_GNOME_WAL_COLLISION:-0} == 0 &&
        ${AEROGRID_GNOME_TRACE:-} == 0 && ${AEROGRID_GNOME_WAL_TIMINGS:-} == 0 &&
        ${AEROGRID_X11_WAL_TIMINGS:-} == 0 && $GSETTINGS_BACKEND == keyfile &&
        -d $XDG_RUNTIME_DIR && -O $XDG_RUNTIME_DIR &&
        $(realpath "$XDG_RUNTIME_DIR") == "$XDG_RUNTIME_DIR" && $(stat -c %a "$XDG_RUNTIME_DIR") == 700 &&
        $root =~ ^/tmp/aerogrid-test\.[[:alnum:]]{8}$ && -O $root &&
        $(realpath "$root") == "$root" && $(stat -c %a "$root") == 700 &&
        $HOME == "$root/home" && $XDG_DATA_HOME == "$root/data" && $XDG_CONFIG_HOME == "$root/config" &&
        $XDG_CACHE_HOME == "$root/cache" && $XDG_STATE_HOME == "$root/state" &&
        $(readlink "/proc/$PPID/exe") == */dbus-run-session && -n $DBUS_SESSION_BUS_ADDRESS &&
        -z ${DISPLAY:-}${WAYLAND_DISPLAY:-}${WAYLAND_SOCKET:-} ]]
fi
if [[ ${AEROGRID_MODAL:-0} == 1 ]]; then
    [[ ${AEROGRID_GESTURES:-0} == 0 ]]
    root=${XDG_RUNTIME_DIR%/run}
    [[ $1 == gnome && $fixture == fixture.py && ${AEROGRID_MIXED:-0} == 0 &&
        ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 && $GSETTINGS_BACKEND == keyfile &&
        $root =~ ^/tmp/aerogrid-test\.[[:alnum:]]{8}$ && -O $root &&
        $(realpath "$root") == "$root" && $(stat -c %a "$root") == 700 &&
        $HOME == "$root/home" && $XDG_DATA_HOME == "$root/data" && $XDG_CONFIG_HOME == "$root/config" &&
        $XDG_CACHE_HOME == "$root/cache" && $XDG_STATE_HOME == "$root/state" &&
        $(readlink "/proc/$PPID/exe") == */dbus-run-session && -n $DBUS_SESSION_BUS_ADDRESS &&
        -z ${DISPLAY:-}${WAYLAND_DISPLAY:-}${WAYLAND_SOCKET:-} ]]
fi
if [[ ${AEROGRID_GESTURES:-0} == 1 ]]; then
    root=${XDG_RUNTIME_DIR%/run}
    [[ $1 == gnome && $fixture == fixture.py && ${AEROGRID_MIXED:-0} == 0 &&
        ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 && $GSETTINGS_BACKEND == keyfile &&
        $HOME == "$root/home" && $XDG_DATA_HOME == "$root/data" && $XDG_CONFIG_HOME == "$root/config" &&
        -O $root && $(realpath "$root") == "$root" && $(stat -c %a "$root") == 700 &&
        $(readlink "/proc/$PPID/exe") == */dbus-run-session && -n $DBUS_SESSION_BUS_ADDRESS &&
        -z ${DISPLAY:-}${WAYLAND_DISPLAY:-}${WAYLAND_SOCKET:-} ]]
fi
# Shell opens a system-bus connection even in headless mode. Route it to the
# disposable bus, never to the host's login manager or power services.
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
export AEROSPACE_SOCKET="$XDG_RUNTIME_DIR/aerospace-rs/s.sock"
"$bin/aerospaced" --install-bridge "$1"
if [[ $1 == gnome ]]; then
if [[ ${AEROGRID_MINIMIZE_REFRESH:-0} == 1 ]]; then
    # Fault injection only in the disposable installed copy.
    bridge="$XDG_DATA_HOME/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/extension.js"
    grep -Fxq '    _send(msg) {' "$bridge"
    sed -i '/^    _send(msg) {$/r tests/e2e/linux-wayland/minimize-refresh.js' "$bridge"
    sed -i '/^    _cmdHideAndFocus(hides, focus) {$/a\
        if (this._cutAt \&\& !this._lateHidden \&\& hides.length === 2) {\
            this._visibleBeforeHide = this._snapshot(false);\
            this._lateHidden = [];\
        }' "$bridge"
    grep -Fxq '                this._handleDaemonMessage(msg);' "$bridge"
    sed -i '/^                this\._handleDaemonMessage(msg);$/r tests/e2e/linux-wayland/disable-refresh.js' "$bridge"
fi
observer="$XDG_DATA_HOME/gnome-shell/extensions/observer@aerogrid.test"
mkdir "$observer"
if [[ ${AEROGRID_MODAL:-0} == 1 ]]; then
    cp tests/e2e/linux-wayland/modal.js "$observer/extension.js"
else
    cp tests/e2e/linux-wayland/observer.js "$observer/extension.js"
fi
if [[ ${AEROGRID_MODAL:-0} != 1 && ${AEROGRID_GNOME_TRACE:-1} != 0 ]]; then
    # Only the private installed copies are instrumented.
    bridge="$XDG_DATA_HOME/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/extension.js"
    cat tests/e2e/linux-wayland/rehide-trace.js >> "$bridge"
    grep -Fq 'Optional diagnostic flush' "$observer/extension.js"
    sed -i '/Optional diagnostic flush/r tests/e2e/linux-wayland/flush-rehide-trace.js' "$observer/extension.js"
fi
cp tests/e2e/linux-wayland/virtual-input.js "$observer/"
cat > "$observer/metadata.json" <<'EOF'
{"uuid":"observer@aerogrid.test","name":"AeroGrid test observer","description":"Observe fixture frames","shell-version":["46","47","48","49","50","51"]}
EOF
if [[ ${AEROGRID_GESTURES:-0} == 1 ]]; then
    # Shell temporarily disables later extensions when removing an earlier
    # one. Load the virtual seat owner first so it survives bridge disable.
    gsettings set org.gnome.shell enabled-extensions "['observer@aerogrid.test']"
else
    gsettings set org.gnome.shell enabled-extensions "['observer@aerogrid.test', 'aerospace-rs@aerospace-rs.io']"
fi
gsettings set org.gnome.desktop.interface enable-animations false
outputs=(--virtual-monitor "${width}x800")
if [[ ${AEROGRID_MIXED:-0} != 0 ]]; then
    case "$AEROGRID_MIXED" in
        1|occupied|pending) ;;
        *) echo "AEROGRID_MIXED must be 0, 1, occupied or pending" >&2; exit 2 ;;
    esac
    gsettings set org.gnome.mutter experimental-features "['scale-monitor-framebuffer']"
    outputs+=(--virtual-monitor 2560x1600)
fi
gnome-shell --version
debug=()
if [[ ${AEROGRID_MIXED:-0} == pending ]]; then
    debug=(WAYLAND_DEBUG=server)
fi
(export AEROGRID_HEADLESS_PID=$BASHPID
exec env "${debug[@]}" gnome-shell --wayland --no-x11 --headless "${outputs[@]}" --wayland-display aerogrid-test) \
    >"$XDG_RUNTIME_DIR/shell.log" 2>&1 &
else
    observer="$XDG_DATA_HOME/kwin/scripts/ag-observer"
    mkdir -p "$observer/contents/ui"
    cp tests/e2e/linux-wayland/observer.qml "$observer/contents/ui/main.qml"
    cat > "$observer/metadata.json" <<'EOF'
{"KPackageStructure":"KWin/Script","KPlugin":{"Id":"ag-observer","Name":"Fixture observer","Version":"1.0"},"X-Plasma-API":"declarativescript","X-Plasma-MainScript":"ui/main.qml"}
EOF
    cat > "$XDG_CONFIG_HOME/kwinrc" <<'EOF'
[Plugins]
aerospace-rsEnabled=true
ag-observerEnabled=true
EOF
    if [[ ${AEROGRID_KWIN_EXISTING:-0} == 1 ]]; then
        sed -i 's/aerospace-rsEnabled=true/aerospace-rsEnabled=false/' "$XDG_CONFIG_HOME/kwinrc"
    fi
    export KWIN_COMPOSE=Q QT_QUICK_BACKEND=software
    kwin_wayland --version
    kwin_wayland --virtual --width "$width" --height 800 --no-lockscreen --socket aerogrid-test \
        >"$XDG_RUNTIME_DIR/shell.log" 2>&1 &
fi
shell_pid=$!
export AEROGRID_SHELL_PID=$shell_pid
stop_compositor() {
    kill "$shell_pid" 2>/dev/null || true
    for ((i=0; i<50; i++)); do
        kill -0 "$shell_pid" 2>/dev/null || break
        sleep 0.1
    done
    kill -KILL "$shell_pid" 2>/dev/null || true
    wait "$shell_pid" || true
}
trap stop_compositor EXIT
export WAYLAND_DISPLAY=aerogrid-test
for ((i=0; i<200; i++)); do
    kill -0 "$shell_pid"
    if [[ ${AEROGRID_GESTURES:-0} == 1 && -s $XDG_RUNTIME_DIR/frames.json && -z ${enabled:-} ]]; then
        gsettings set org.gnome.shell enabled-extensions "['observer@aerogrid.test', 'aerospace-rs@aerospace-rs.io']"
        enabled=1
    fi
    if [[ $1 == kde && -S $XDG_RUNTIME_DIR/$WAYLAND_DISPLAY ]] &&
        grep -q 'AG-FRAMES:' "$XDG_RUNTIME_DIR/shell.log"; then
        exec_ready=1
        break
    elif [[ $1 == gnome && -s $XDG_RUNTIME_DIR/frames.json && -S $XDG_RUNTIME_DIR/$WAYLAND_DISPLAY ]] &&
        gdbus introspect --session --dest org.gnome.Shell --object-path /org/aerospace_rs/GnomeBridge |
            grep -q 'org.aerospace_rs.GnomeBridge'; then
        exec_ready=1
        break
    fi
    sleep 0.1
done
[[ ${exec_ready:-0} == 1 ]] || { echo 'Shell extensions did not become ready' >&2; exit 1; }
if [[ ${AEROGRID_MODAL:-0} == 1 ]]; then
    /usr/bin/python3 -B tests/e2e/linux-wayland/modal.py "$shell_pid" "$bin"
    exit
fi
AEROGRID_SHELL_PID=$shell_pid /usr/bin/python3 -B tests/e2e/desktop.py "$XDG_RUNTIME_DIR" "$bin/aerospaced" "$bin/aerospace" \
    /usr/bin/python3 "tests/e2e/linux-wayland/$fixture"
