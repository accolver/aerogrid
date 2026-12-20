#!/usr/bin/env bash
# Negative controls for the real private Shell. Only inject faults at the
# readiness probe or the initial teardown signal; keep the real wait status.
set -euo pipefail
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export scratch AEROGRID_DIAGNOSTICS="$scratch/unused" AEROGRID_TOOLKIT=gtk AEROGRID_MIXED=0
kill() {
    if [[ ${XDG_CURRENT_DESKTOP:-} == GNOME && ${XDG_RUNTIME_DIR:-} == /tmp/aerogrid-test.*/run &&
          ${shell_pid:-} && ${!#} == "$shell_pid" ]]; then
        if [[ ${FUNCNAME[1]:-} == stop_compositor && $# == 1 ]]; then
            printf '%s %s\n' "${XDG_RUNTIME_DIR%/run}" "$shell_pid" > "$scratch/work"
            if [[ $teardown == drop ]]; then return 0; fi
            # Model a failed TERM with a child already exiting. Deliver the
            # selected signal for real, but report a distinct send failure.
            builtin kill "-$teardown" "$shell_pid" || return 1
            return 43
        elif [[ $1 == -0 && $fail_probe == yes && ${FUNCNAME[1]:-} != stop_compositor ]]; then
            return 42
        fi
    fi
    builtin kill "$@"
}
export -f kill
check_teardown() {
    local -x teardown=$1 fail_probe=$2
    local term_rc=$3 wait_rc=$4 expected=$5 status=0 log work pid
    log=$(bash "$(dirname "$0")/run-compositor.sh" gnome 2>&1) || status=$?
    if [[ $status != "$expected" || $log != *"GNOME Shell teardown: TERM=$term_rc wait=$wait_rc"* ]]; then
        echo "$log" >&2
        echo "Expected TERM=$term_rc wait=$wait_rc and exit $expected, got $status" >&2
        exit 1
    fi
    if [[ $fail_probe == no && $log != *"PASS: both original frames restored after SIGKILL"* ]]; then
        echo "$log" >&2
        exit 1
    fi
    # Expected failures retain their private homes. Only remove the one
    # recorded by our own teardown hook, never a path parsed from logs.
    read -r work pid < "$scratch/work"
    [[ $pid =~ ^[1-9][0-9]*$ ]]
    if builtin kill -0 "$pid" 2>/dev/null; then
        echo "Private Shell $pid still running after teardown in $work" >&2
        exit 1
    fi
    [[ $work =~ ^/tmp/aerogrid-test\.[a-zA-Z0-9]{8}$ && -O $work && ! -L $work ]]
    rm -rf "$work"
    rm "$scratch/work"
    echo "PASS: probe_failure=$fail_probe TERM=$term_rc wait=$wait_rc exit=$status Shell $pid gone"
}

# Signal behavior, fail readiness, TERM result, child status, harness status.
check_teardown drop no  0 137 137
check_teardown drop yes 0 137 42
check_teardown TERM no  43 0   43
check_teardown KILL no  43 137 137
check_teardown KILL yes 43 137 42
