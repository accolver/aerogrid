#!/usr/bin/env bash
# Negative controls for the real private Shell. Drop TERM to exercise the
# bounded KILL fallback, both after success and after a failed readiness check.
set -euo pipefail
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export scratch AEROGRID_DIAGNOSTICS="$scratch/unused" AEROGRID_TOOLKIT=gtk AEROGRID_MIXED=0
kill() {
    if [[ ${XDG_CURRENT_DESKTOP:-} == GNOME && ${XDG_RUNTIME_DIR:-} == /tmp/aerogrid-test.*/run &&
          ${shell_pid:-} && ${!#} == "$shell_pid" ]]; then
        if [[ ${FUNCNAME[1]:-} == stop_compositor && $# == 1 ]]; then
            printf '%s\n' "${XDG_RUNTIME_DIR%/run}" > "$scratch/work"
            return 0
        elif [[ $1 == -0 && $fail_probe == yes && ${FUNCNAME[1]:-} != stop_compositor ]]; then
            return 42
        fi
    fi
    builtin kill "$@"
}
export -f kill
export fail_probe
for fail_probe in no yes; do
    expected=137
    if [[ $fail_probe == yes ]]; then expected=42; fi
    status=0
    log=$(bash "$(dirname "$0")/run-compositor.sh" gnome 2>&1) || status=$?
    if [[ $status != "$expected" || $log != *"GNOME Shell teardown: TERM=0 wait=137"* ]]; then
        echo "$log" >&2
        echo "Expected SIGKILL at teardown and exit $expected, got $status" >&2
        exit 1
    fi
    if [[ $fail_probe == no && $log != *"PASS: both original frames restored after SIGKILL"* ]]; then
        echo "$log" >&2
        exit 1
    fi
    # Expected failures retain their private homes. Only remove the one
    # recorded by our own teardown hook, never a path parsed from logs.
    read -r work < "$scratch/work"
    [[ $work =~ ^/tmp/aerogrid-test\.[a-zA-Z0-9]{8}$ && -O $work && ! -L $work ]]
    rm -rf "$work"
    rm "$scratch/work"
done
