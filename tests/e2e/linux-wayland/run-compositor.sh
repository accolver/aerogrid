#!/usr/bin/env bash
# Run only in an isolated headless Shell, never the caller's desktop.
set -euo pipefail
cd "$(dirname "$0")/../../.."
umask 077
case "${AEROGRID_KWIN_WAL_TIMINGS-0}" in
    0) ;;
    1)
        [[ ${1:-} == kde && -n ${AEROGRID_WAYLAND_SOAK_SECONDS-} &&
            ${AEROGRID_BUDGETS-0} == 0 && ${AEROGRID_MEASURE_LOADED-0} == 0 &&
            ${AEROGRID_KWIN_LOADED_SERVICE-0} == 0 && ${AEROGRID_GNOME_LOADED_CHORDS-0} == 0 &&
            ${AEROGRID_KWIN_RELOAD-0} == 0 && ${AEROGRID_BLOCKED_RELOAD-0} == 0 ]] || {
            echo 'AEROGRID_KWIN_WAL_TIMINGS=1 requires the private kde soak alone' >&2
            exit 2
        } ;;
    *) echo 'AEROGRID_KWIN_WAL_TIMINGS must be 0 or 1' >&2; exit 2 ;;
esac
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
        ! -v AEROGRID_KWIN_DELTA && ${AEROGRID_KWIN_REVERSE:-0} == 0 &&
        ${AEROGRID_KWIN_DRAW:-0} == 0 && ${AEROGRID_KWIN_OCCUPIED:-0} == 0 &&
        ${AEROGRID_KWIN_REPLACEMENT:-0} == 0 && ${AEROGRID_KWIN_MID_SHOW:-0} == 0 &&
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
        ${AEROGRID_GNOME_TRAY_QUIT:-0} == 0 && ${AEROGRID_GNOME_RESTORE_FAILURE:-0} == 0 &&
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
soak=${AEROGRID_WAYLAND_SOAK_SECONDS-0}
if [[ ${AEROGRID_WAYLAND_SOAK_SECONDS+x} ]]; then
    [[ $soak =~ ^[1-9][0-9]{0,4}$ && $soak -le 86400 && ${AEROGRID_BUDGETS:-0} == 0 ]] || {
        echo 'Use AEROGRID_WAYLAND_SOAK_SECONDS=1..86400 without benchmarks' >&2
        exit 2
    }
fi
if [[ ${AEROGRID_GNOME_REPLACE:-0} == 1 ]]; then
    [[ ${AEROGRID_GNOME_PRUNE:-0} == 0 && ${AEROGRID_KWIN_EXISTING:-0} == 0 ]]
    export AEROGRID_MID_SHOW=1
fi
if [[ ${AEROGRID_GNOME_PRUNE:-0} == 1 ]]; then
    export AEROGRID_MID_SHOW=1
fi
if [[ ${AEROGRID_MID_SHOW:-0} == 1 ]]; then
    [[ $soak == 0 && $1 == gnome && ${AEROGRID_MODAL:-0} == 0 && ${AEROGRID_MIXED:-0} == 0 && ${AEROGRID_GESTURES:-0} == 0 &&
        ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 && ${AEROGRID_BUDGETS:-0} == 0 &&
        ${AEROGRID_GNOME_WAL_COLLISION:-0} == 0 && ${AEROGRID_GNOME_TRAY_QUIT:-0} == 0 &&
        ${AEROGRID_GNOME_RESTORE_FAILURE:-0} == 0 ]] || exit 2
    bin="$PWD/target/release"
    export AEROGRID_GNOME_TRACE=0
fi
outputs_kde=()
if [[ -v AEROGRID_KWIN_DELTA || ${AEROGRID_KWIN_REVERSE:-0} != 0 || ${AEROGRID_KWIN_DRAW:-0} != 0 ]]; then
    [[ $soak == 0 && ${AEROGRID_KWIN_OCCUPIED:-0} == equal &&
        ${AEROGRID_KWIN_DELTA:-} =~ ^(0|1|2|18|19)$ &&
        ${AEROGRID_KWIN_REVERSE:-0} =~ ^[01]$ && ${AEROGRID_KWIN_DRAW:-0} =~ ^[01]$ ]] ||
        { echo 'Expected equal occupied outputs, delta 0/1/2/18/19 and binary reverse/draw flags' >&2; exit 2; }
fi
if [[ ${AEROGRID_KWIN_SHORTCUT:-0} != 0 ]]; then
    [[ $soak == 0 && $AEROGRID_KWIN_SHORTCUT == 1 && $1 == kde && $fixture == fixture.py &&
       ${AEROGRID_KWIN_OCCUPIED:-0} == 0 &&
       ${AEROGRID_KWIN_PRIORITY:-0} == 0 && ${AEROGRID_KWIN_EXISTING:-0} == 0 &&
       ${AEROGRID_BUDGETS:-0} == 0 && ${AEROGRID_MIXED:-0} == 0 &&
       ${AEROGRID_MODAL:-0} == 0 && ${AEROGRID_GESTURES:-0} == 0 &&
       ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 ]]
    unset KDE_FULL_SESSION KDE_SESSION_VERSION KDE_SESSION_UID XDG_CONFIG_DIRS
fi
case ${AEROGRID_KWIN_OCCUPIED:-0} in
    0) ;;
    1|equal) [[ ${AEROGRID_KWIN_PRIORITY:-0} == 0 ]] ;;
    *) echo 'AEROGRID_KWIN_OCCUPIED must be 0, 1 or equal' >&2; exit 2 ;;
esac
if [[ ${AEROGRID_KWIN_PRIORITY:-0} == 1 || ${AEROGRID_KWIN_OCCUPIED:-0} != 0 ]]; then
    [[ $soak == 0 && $1 == kde && $fixture == fixture.py && ${AEROGRID_KWIN_EXISTING:-0} == 0 &&
       ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 && ${AEROGRID_GESTURES:-0} == 0 &&
       ${AEROGRID_MODAL:-0} == 0 && ${AEROGRID_GNOME_WAL_COLLISION:-0} == 0 &&
       ${AEROGRID_BUDGETS:-0} == 0 && ${AEROGRID_MIXED:-0} == 0 ]]
    outputs_kde=(--output-count 2)
    unset KSCREEN_BACKEND
fi
if [[ $soak != 0 || ${AEROGRID_BUDGETS:-0} != 0 ]]; then
    [[ ( $soak != 0 || $AEROGRID_BUDGETS == 1 || $AEROGRID_BUDGETS == loaded || $AEROGRID_BUDGETS == loaded-live ) &&
        $fixture == fixture.py && ${AEROGRID_MIXED:-0} == 0 &&
        ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 && ${AEROGRID_GESTURES:-0} == 0 &&
        ${AEROGRID_KWIN_EXISTING:-0} == 0 && ${AEROGRID_MODAL:-0} == 0 &&
        ${AEROGRID_GNOME_WAL_COLLISION:-0} == 0 ]] || {
        echo 'Run soak or AEROGRID_BUDGETS=1, loaded or loaded-live alone with the GTK fixture' >&2
        exit 2
    }
    bin="$PWD/target/release"
    limit=$((240 + soak))
    if [[ ${AEROGRID_BUDGETS:-} == loaded* ]]; then
        width=8016
        limit=360
        if [[ ${AEROGRID_GNOME_LOADED_CHORDS:-0} == 1 || $service == 1 ]]; then
            limit=480
        fi
    fi
fi
collision=${AEROGRID_GNOME_WAL_COLLISION:-0}
case "${AEROGRID_GNOME_OPEN_SCHED-0}:${AEROGRID_GNOME_STATE_WAL-0}" in
    0:0) ;;
    1:0|1:1)
        [[ $1 == gnome && $fixture == qt_fixture.py && $soak == 0 && $collision == 0 &&
           ${AEROGRID_GNOME_TRACE-1} != 0 && ${AEROGRID_BUDGETS:-0} == 0 &&
           ${AEROGRID_MID_SHOW:-0} == 0 && ${AEROGRID_MIXED:-0} == 0 &&
           ${AEROGRID_GESTURES:-0} == 0 && ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 &&
           ${AEROGRID_MODAL:-0} == 0 && ${AEROGRID_BLOCKED_RELOAD:-0} == 0 &&
           ${AEROGRID_GNOME_RESTORE_FAILURE:-0} == 0 && ${AEROGRID_GNOME_TRAY_QUIT:-0} == 0 ]] || exit 2 ;;
    *) exit 2 ;;
esac
[[ $collision == 0 || $collision == 1 ]] || exit 2
[[ ${AEROGRID_GNOME_WAL_DELAY:-0} == 0 || ( $collision == 1 && $AEROGRID_GNOME_WAL_DELAY == 1 ) ]] || exit 2
if [[ $collision == 1 ]]; then
    [[ $1 == gnome && $soak == 0 && ${AEROGRID_BUDGETS:-0} == 0 &&
        $fixture == fixture.py && ${AEROGRID_MIXED:-0} == 0 && ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 &&
        ${AEROGRID_GNOME_TRACE:-1} != 0 && ${AEROGRID_GESTURES:-0} == 0 &&
        ${AEROGRID_MODAL:-0} == 0 && ${AEROGRID_BLOCKED_RELOAD:-0} == 0 &&
        ${AEROGRID_GNOME_RESTORE_FAILURE:-0} == 0 && ${AEROGRID_GNOME_TRAY_QUIT:-0} == 0 ]] || exit 2
fi
replacement=${AEROGRID_KWIN_REPLACEMENT:-0}
if [[ $replacement != 0 || ${AEROGRID_KWIN_MID_SHOW:-0} != 0 ]]; then
    [[ $soak == 0 && ${AEROGRID_KWIN_SHORTCUT:-0} == 0 ]] || exit 2
    [[ ${AEROGRID_KWIN_OCCUPIED:-0} == 0 && ${AEROGRID_KWIN_PRIORITY:-0} == 0 &&
       ${AEROGRID_MODAL:-0} == 0 && ${AEROGRID_GNOME_WAL_COLLISION:-0} == 0 ]] || exit 2
fi
[[ $replacement == 0 || ( $replacement == 1 && ${AEROGRID_KWIN_MID_SHOW:-0} == 0 &&
    $1 == kde && ${AEROGRID_KWIN_EXISTING:-0} == 0 && ${AEROGRID_BUDGETS:-0} == 0 &&
    ${AEROGRID_GESTURES:-0} == 0 ) ]] || exit 2
case ${AEROGRID_KWIN_MID_SHOW:-0} in
    0) ;;
    before|live|partial|partial-before|no-receipt)
        [[ $1 == kde && $fixture == fixture.py && ${AEROGRID_KWIN_EXISTING:-0} == 0 &&
           ${AEROGRID_BUDGETS:-0} == 0 && ${AEROGRID_GESTURES:-0} == 0 &&
           ${AEROGRID_MIXED:-0} == 0 && ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 ]] || exit 2 ;;
    *) echo 'AEROGRID_KWIN_MID_SHOW must be before, live, partial, partial-before or no-receipt' >&2; exit 2 ;;
esac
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
            if [[ $fixture == qt_fixture.py ]]; then
                cp "$work/run/adoption-live.json" "$AEROGRID_DIAGNOSTICS/" || true
            fi
        fi
        rm -rf "$work"
    else
        status=$?
        if [[ ${AEROGRID_KWIN_WAL_TIMINGS-0} == 1 ]]; then
            # Only export the sanitized projection. Keep raw files private.
            diagnostics=${AEROGRID_DIAGNOSTICS:-/diagnostics}
            echo "KWin soak failed; diagnostics retained in $work" >&2
            if [[ -d $diagnostics && -f $work/run/failure.json ]]; then
                cp "$work/run/failure.json" "$diagnostics/" || true
            fi
            exit "$status"
        fi
        if [[ $1 == gnome ]]; then
            # Diagnostic collection must not replace the private session's failure.
            set +e
        fi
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
        if [[ $1 == gnome ]]; then exit "$status"; fi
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
observer_first=0
if [[ ${AEROGRID_MODAL:-0} == 1 || ${AEROGRID_KWIN_SHORTCUT:-0} == 1 ]]; then
    [[ ${AEROGRID_GESTURES:-0} == 0 ]]
    [[ $1 == gnome || ${AEROGRID_KWIN_SHORTCUT:-0} == 1 ]]
    root=${XDG_RUNTIME_DIR%/run}
    [[ $fixture == fixture.py && ${AEROGRID_MIXED:-0} == 0 &&
        ${AEROGRID_MINIMIZE_REFRESH:-0} == 0 && $GSETTINGS_BACKEND == keyfile &&
        $root =~ ^/tmp/aerogrid-test\.[[:alnum:]]{8}$ && -O $root &&
        $(realpath "$root") == "$root" && $(stat -c %a "$root") == 700 &&
        $HOME == "$root/home" && $XDG_DATA_HOME == "$root/data" && $XDG_CONFIG_HOME == "$root/config" &&
        $XDG_CACHE_HOME == "$root/cache" && $XDG_STATE_HOME == "$root/state" &&
        $(readlink "/proc/$PPID/exe") == */dbus-run-session && -n $DBUS_SESSION_BUS_ADDRESS &&
        -z ${DISPLAY:-}${WAYLAND_DISPLAY:-}${WAYLAND_SOCKET:-} ]]
fi
if [[ $collision == 1 || $soak != 0 || ${AEROGRID_GESTURES:-0} == 1 || ${AEROGRID_MID_SHOW:-0} == 1 ||
      ${AEROGRID_KWIN_MID_SHOW:-0} != 0 || $replacement == 1 ]]; then
    root=${XDG_RUNTIME_DIR%/run}
    [[ ( $soak != 0 || $1 == gnome || ${AEROGRID_KWIN_MID_SHOW:-0} != 0 || $replacement == 1 ) &&
        $fixture == fixture.py && ${AEROGRID_MIXED:-0} == 0 &&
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
if [[ $soak != 0 ]]; then
    ulimit -c 0
    exec 3> >(/usr/bin/python3 -B tests/e2e/wayland_soak.py "$XDG_RUNTIME_DIR/shell.log")
    export AEROGRID_SOAK_LOG_PID=$!
else
    exec 3>"$XDG_RUNTIME_DIR/shell.log"
fi
if [[ $1 == gnome ]]; then
if [[ $collision == 1 ]]; then
    cc -Wall -Wextra -Werror -shared -fPIC tests/e2e/linux-wayland/gnome-collision.c -o "$root/collision.so"
fi
bridge="$XDG_DATA_HOME/gnome-shell/extensions/aerospace-rs@aerospace-rs.io/extension.js"
if [[ ${AEROGRID_GNOME_RESTORE_FAILURE:-0} == 1 ]]; then
    # Refuse one live window only in this disposable Shell. Log the actual UDS reply.
    sed -i '/^    _setMinimized(/,/^    }$/ {
        /^                win\.unminimize();$/i\
                if (!this._allowRetry && GLib.file_test(`${GLib.getenv("XDG_RUNTIME_DIR")}/refuse`, GLib.FileTest.EXISTS)) {\
                    this._refusedId ??= winId;\
                    if (winId === this._refusedId) {\
                        console.log("AG-REFUSED");\
                        throw new Error("test refusal");\
                    }\
                }
    }
    /^            RecoverWindows: () => {$/a\
                this._allowRetry = GLib.file_test(`${GLib.getenv("XDG_RUNTIME_DIR")}/allow-retry`, GLib.FileTest.EXISTS);
    /^    _send(msg) {$/a\
        if (msg.type === "RestoreSummary") console.log(`AG-RESTORE:${msg.restored}:${msg.failed}`);
    ' "$bridge"
    grep -q 'test refusal' "$bridge"
fi
if [[ ${AEROGRID_MID_SHOW:-0} == 1 ]]; then
    if [[ ${AEROGRID_GNOME_PRUNE:-0} == 1 ]]; then
        cc -Wall -Wextra -Werror -shared -fPIC tests/e2e/linux-wayland/gnome-prune.c -o "$root/prune.so"
        # Count even redundant native calls that emit no minimize signal.
        sed -i '/\.unminimize();$/i\                this._nativeRestores = (this._nativeRestores ?? 0) + 1;' "$bridge"
    fi
    grep -Fxq '                        this._recoverAllHiddenSync();' "$bridge"
    sed -i '
        /this\._disconnectRestoreTimer = GLib.timeout_add(/i\            this._armedUs = GLib.get_monotonic_time();
        /^                        this\._recoverAllHiddenSync();$/i\                        this._firedUs = GLib.get_monotonic_time();
        s/^                        this\._recoverAllHiddenSync();$/                        this._timerResult = this._recoverAllHiddenSync();/
    ' "$bridge"
    if [[ ${AEROGRID_GNOME_REPLACE:-0} == 1 ]]; then
        [[ $(grep -c '\.unminimize();$' "$bridge") == 2 ]]
        sed -i '
            /\.unminimize();$/i\                global.aeroReplacement.restores++;
            /this\._armedUs =/i\            global.aeroReplacement.arms++;
            /this\._firedUs =/i\                        global.aeroReplacement.fires++;
        ' "$bridge"
        cat tests/e2e/linux-wayland/replacement.js >> "$bridge"
    else
        cat tests/e2e/linux-wayland/mid-show.js >> "$bridge"
    fi
fi
if [[ ${AEROGRID_MINIMIZE_REFRESH:-0} == 1 ]]; then
    # Fault injection only in the disposable installed copy.
    grep -Fxq '    _send(msg) {' "$bridge"
    sed -i '/^    _send(msg) {$/r tests/e2e/linux-wayland/minimize-refresh.js' "$bridge"
    sed -i '/^    _cmdHideAndFocus(hides, focus) {$/a\
        if (this._cutAt \&\& !this._lateHidden \&\& hides.length === 2) {\
            this._visibleBeforeHide = this._snapshot(false);\
            this._lateHidden = [];\
        }' "$bridge"
    [[ $(grep -Ec '^[[:space:]]+this\._handleDaemonMessage\(msg\);$' "$bridge") == 1 ]]
    sed -i '/^[[:space:]]\+this\._handleDaemonMessage(msg);$/r tests/e2e/linux-wayland/disable-refresh.js' "$bridge"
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
if [[ ${AEROGRID_GESTURES:-0} == 1 || ${AEROGRID_MODAL:-0} == 1 ||
      ${AEROGRID_GNOME_REPLACE:-0} == 1 ]]; then
    # Let Shell finish startup before installing the bridge's panel actor.
    # Load the virtual seat owner first so it survives bridge disable.
    observer_first=1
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
    >&3 3>&- 2>&1 &
else
    observer="$XDG_DATA_HOME/kwin/scripts/ag-observer"
    mkdir -p "$observer/contents/ui"
    cp tests/e2e/linux-wayland/observer.qml "$observer/contents/ui/main.qml"
    if [[ $replacement == 1 ]]; then
        /usr/bin/python3 -B tests/e2e/kwin_replacement.py
    elif [[ ${AEROGRID_KWIN_MID_SHOW:-0} != 0 ]]; then
        /usr/bin/python3 -B tests/e2e/kwin_mid_show.py
        if [[ $AEROGRID_KWIN_MID_SHOW == before || $AEROGRID_KWIN_MID_SHOW == partial-before ]]; then
            cc -shared -fPIC -Wall -Wextra -Werror tests/e2e/linux-wayland/kwin-prune.c \
                -o "$XDG_RUNTIME_DIR/kwin-prune.so"
        fi
    fi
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
    export QT_QUICK_BACKEND=software
    export QT_LOGGING_RULES='qml.debug=true;js.debug=true'
    export QT_FORCE_STDERR_LOGGING=1
    kwin_ver=$(kwin_wayland --version)
    printf '%s\n' "$kwin_ver"
    # KWin 6.8+ removed the QPainter compositor backend and exits if KWIN_COMPOSE=Q is set.
    if [[ $kwin_ver =~ ([0-9]+)\.([0-9]+) ]] &&
        (( BASH_REMATCH[1] < 6 || (BASH_REMATCH[1] == 6 && BASH_REMATCH[2] < 8) )); then
        export KWIN_COMPOSE=Q
    else
        unset KWIN_COMPOSE
    fi
    if [[ ${AEROGRID_KWIN_OCCUPIED:-0} != 0 ]]; then
        printf '%s\n' "$kwin_ver" | grep -Eq '^kwin(_wayland)? 6\.3\.6$'
    fi
    kwin_wayland --virtual "${outputs_kde[@]}" --width "$width" --height 800 --no-lockscreen --socket aerogrid-test \
        >&3 3>&- 2>&1 &
fi
shell_pid=$!
exec 3>&-
export AEROGRID_SHELL_PID=$shell_pid
stop_compositor() {
    local status=$? term_rc=0 shell_rc=0 failed=0 i
    if [[ $soak != 0 ]]; then
        kill -0 "$AEROGRID_SOAK_LOG_PID" 2>/dev/null || failed=1
    fi
    kill "$shell_pid" 2>/dev/null || term_rc=$?
    for ((i=0; i<50; i++)); do
        kill -0 "$shell_pid" 2>/dev/null || break
        sleep 0.1
    done
    if ((i == 50)) || [[ $XDG_CURRENT_DESKTOP == KDE ]]; then
        kill -KILL "$shell_pid" 2>/dev/null || true
    fi
    wait "$shell_pid" || shell_rc=$?
    if [[ $XDG_CURRENT_DESKTOP == GNOME ]] && ((term_rc || shell_rc)); then
        echo "GNOME Shell teardown: TERM=$term_rc wait=$shell_rc" >&2
        # Only override a passing fixture. Prefer the actual child status
        # if Shell had already crashed before we could send TERM.
        if ((status == 0)); then
            status=${shell_rc}
            if ((status == 0)); then status=$term_rc; fi
        fi
    fi
    if [[ $soak != 0 ]]; then
        for ((i=0; i<50; i++)); do
            kill -0 "$AEROGRID_SOAK_LOG_PID" 2>/dev/null || break
            sleep 0.1
        done
        kill -KILL "$AEROGRID_SOAK_LOG_PID" 2>/dev/null || true
        wait "$AEROGRID_SOAK_LOG_PID" || failed=1
        if [[ $failed != 0 || -e $XDG_RUNTIME_DIR/shell.error ]]; then
            echo 'Compositor logger failed or recorded script errors' >&2
            if ((status == 0)); then status=1; fi
        fi
    fi
    exit "$status"
}
trap stop_compositor EXIT
export WAYLAND_DISPLAY=aerogrid-test
for ((i=0; i<200; i++)); do
    kill -0 "$shell_pid"
    if [[ $observer_first == 1 && -s $XDG_RUNTIME_DIR/frames.json && -z ${enabled:-} ]]; then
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
if [[ ${exec_ready:-0} != 1 ]]; then
    echo 'Shell extensions did not become ready' >&2
    if [[ ${AEROGRID_MODAL:-0} == 1 ]]; then
        if [[ -s $XDG_RUNTIME_DIR/modal-startup.json ]]; then
            cat "$XDG_RUNTIME_DIR/modal-startup.json" >&2
        fi
        timeout 2 gdbus call --session --dest org.gnome.Shell \
            --object-path /org/gnome/Shell \
            --method org.gnome.Shell.Extensions.GetExtensionInfo observer@aerogrid.test \
            | head -c 2048 >&2 || true
    fi
    exit 1
fi
if [[ ${AEROGRID_MODAL:-0} == 1 ]]; then
    /usr/bin/python3 -B tests/e2e/linux-wayland/modal.py "$shell_pid" "$bin"
    exit
fi
AEROGRID_SHELL_PID=$shell_pid /usr/bin/python3 -B tests/e2e/desktop.py "$XDG_RUNTIME_DIR" "$bin/aerospaced" "$bin/aerospace" \
    /usr/bin/python3 "tests/e2e/linux-wayland/$fixture"
