#!/usr/bin/env bash
# L5 Real-OS macOS E2E Verification Harness (`TDD.md §12.1 L5`, `AGENTS.md §2.2, §6`).
#
# Prerequisites:
#   - macOS 13+ interactive GUI session with Accessibility TCC granted to the stable
#     `target/debug/AeroSpaceRS.app` (or `$AEROSPACE_E2E_APP_DIR/AeroSpaceRS.app`) bundle
#   - Rust toolchain installed; run from the repository root
#   - No competing WM running (quit upstream AeroSpace.app before running)
#
# Exercises:
#   1. `cargo xtask bundle-macos` staging into the stable TCC-trusted bundle path, 10-framework
#      `otool -arch all -L` linkage audit, and inside-out `codesign --verify --strict`
#   2. Launching `AeroSpaceRS.app` with an isolated `--config-path`, `--socket`, `--wal-path`,
#      and `--no-ax-prompt` (never clobbering the user's real config or WAL)
#   3. Real Cocoa fixture windows (two TextEdit windows) tiled on workspace 1, CLI queries,
#      CoreAudio `volume --no-gui` round-trip, `subscribe` JSONL streaming, and workspace 2 switch
#      that genuinely corner-parks the TextEdit windows and writes the isolated WAL
#   4. `SIGKILL` (`kill -9`) crash-recovery test verifying `aerospaced-watchdog` invokes
#      `--recover-only`, clears the isolated WAL, and restores both TextEdit fixture windows back
#      onscreen (non-parked bounds) with bounded polling convergence (zero blind sleeps)
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "ERROR: tests/e2e/macos/run_e2e.sh must run on a macOS host." >&2
  exit 2
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$REPO_ROOT"

mkdir -p "${HOME}/.local/state"
chmod 700 "${HOME}/.local/state" 2>/dev/null || true
WORK_DIR="$(mktemp -d "${HOME}/.local/state/aerospace-rs-e2e.XXXXXX")"
chmod 700 "$WORK_DIR"

# Use a stable TCC-trusted bundle location so `aerospaced-watchdog`'s `/usr/bin/open -g -n`
# preserves Accessibility TCC attribution and `cleanup()` never deletes the bundle out from under it!
APP_OUT="${AEROSPACE_E2E_APP_DIR:-${REPO_ROOT}/target/debug}"
CFG_PATH="${WORK_DIR}/aerospace-e2e.toml"
SOCK_DIR="${WORK_DIR}/run"
WAL_PATH="${WORK_DIR}/recovery.json"
mkdir -p "$APP_OUT" "$SOCK_DIR"
chmod 700 "$SOCK_DIR"
SOCK_PATH="${SOCK_DIR}/s.sock"
DAEMON_PID=""
SUB_PID=""
FIXTURE_OPENED=0

close_fixture_windows() {
  if [[ "$FIXTURE_OPENED" -eq 1 ]]; then
    osascript >/dev/null 2>&1 <<'APPLESCRIPT' || true
tell application "TextEdit"
  repeat with d in (every document whose name starts with "AeroGrid-E2E-")
    close d saving no
  end repeat
end tell
APPLESCRIPT
  fi
}

cleanup() {
  set +e
  if [[ -n "${SUB_PID}" ]] && kill -0 "${SUB_PID}" 2>/dev/null; then
    kill -TERM "${SUB_PID}" 2>/dev/null || true
    wait "${SUB_PID}" 2>/dev/null || true
  fi
  if [[ -n "${DAEMON_PID}" ]] && kill -0 "${DAEMON_PID}" 2>/dev/null; then
    kill -TERM "${DAEMON_PID}" 2>/dev/null || true
    for _ in $(seq 1 30); do
      kill -0 "${DAEMON_PID}" 2>/dev/null || break
      sleep 0.1
    done
  fi
  close_fixture_windows
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

wait_for_condition() {
  local desc="$1"
  local max_iters="$2"
  shift 2
  for _ in $(seq 1 "$max_iters"); do
    if "$@" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "FAIL: timed out waiting for: ${desc}" >&2
  return 1
}

check_fixtures_onscreen() {
  osascript <<'APPLESCRIPT'
tell application "TextEdit"
  set matched to 0
  repeat with w in windows
    try
      set n to name of w
      if n starts with "AeroGrid-E2E-" then
        set b to bounds of w
        set x1 to item 1 of b
        set y1 to item 2 of b
        set x2 to item 3 of b
        set y2 to item 4 of b
        if (x2 - x1) >= 200 and (y2 - y1) >= 150 and x1 >= -50 and y1 >= 0 then
          set matched to matched + 1
        end if
      end if
    end try
  end repeat
  if matched < 2 then error "only " & matched & " fixture window(s) onscreen"
end tell
APPLESCRIPT
}

echo "==> 1. Staging, otool -arch all -L auditing, and inside-out signing AeroSpaceRS.app"
cargo xtask bundle-macos --out-dir "${APP_OUT}"
APP_BUNDLE="${APP_OUT}/AeroSpaceRS.app"
CLI_BIN="${APP_BUNDLE}/Contents/MacOS/aerospace"
DAEMON_BIN="${APP_BUNDLE}/Contents/MacOS/AeroSpaceRS"

/usr/bin/codesign --verify --strict --verbose=2 "${APP_BUNDLE}/Contents/MacOS/aerospaced-watchdog"
/usr/bin/codesign --verify --strict --verbose=2 "${CLI_BIN}"
/usr/bin/codesign --verify --strict --verbose=2 "${APP_BUNDLE}"

cat > "${CFG_PATH}" <<'TOML'
config-version = 2
persistent-workspaces = ['1', '2', '3']
enable-normalization-flatten-containers = true
enable-normalization-opposite-orientation-for-nested-containers = true

[focus-follows-mouse]
enabled = true

[gaps]
inner.horizontal = 8
inner.vertical = 8
outer.left = 8
outer.right = 8
outer.top = 8
outer.bottom = 8
TOML

echo "==> 2. Opening two real TextEdit Cocoa fixture windows"
osascript <<'APPLESCRIPT'
tell application "TextEdit"
  activate
  set d1 to make new document with properties {text:"AeroGrid E2E Fixture 1"}
  set name of front window to "AeroGrid-E2E-1"
  set d2 to make new document with properties {text:"AeroGrid E2E Fixture 2"}
  set name of front window to "AeroGrid-E2E-2"
end tell
APPLESCRIPT
FIXTURE_OPENED=1

echo "==> 3. Launching AeroSpaceRS.app daemon (Accessibility TCC required on ${APP_BUNDLE})"
AEROSPACE_SOCKET="${SOCK_PATH}" "${DAEMON_BIN}" \
  --config-path "${CFG_PATH}" \
  --socket "${SOCK_PATH}" \
  --wal-path "${WAL_PATH}" \
  --no-ax-prompt \
  >"${WORK_DIR}/daemon.log" 2>&1 &
DAEMON_PID=$!

wait_for_condition "daemon IPC socket ready" 60 env AEROSPACE_SOCKET="${SOCK_PATH}" "${CLI_BIN}" list-monitors

echo "==> 4. Verifying live CLI, tiling adoption of TextEdit fixtures, volume --no-gui, and subscribe JSONL"
AEROSPACE_SOCKET="${SOCK_PATH}" "${CLI_BIN}" list-workspaces --all | grep -qx "1"
AEROSPACE_SOCKET="${SOCK_PATH}" "${CLI_BIN}" list-modes --current | grep -qx "main"
AEROSPACE_SOCKET="${SOCK_PATH}" "${CLI_BIN}" config --config-path | grep -Fq "${CFG_PATH}"

wait_for_condition "TextEdit fixtures adopted on workspace 1" 50 \
  bash -c "AEROSPACE_SOCKET='${SOCK_PATH}' '${CLI_BIN}' list-windows --workspace 1 --format '%{app-bundle-id}' | grep -c '^com\.apple\.TextEdit$' | awk '\$1 >= 2 {exit 0} {exit 1}'"

# Safe volume mute-toggle round-trip with --no-gui (restores exact initial mute state).
AEROSPACE_SOCKET="${SOCK_PATH}" "${CLI_BIN}" volume --no-gui mute-toggle
AEROSPACE_SOCKET="${SOCK_PATH}" "${CLI_BIN}" volume --no-gui mute-toggle

# Switch to workspace 2 -> genuinely corner-parks the TextEdit fixtures and commits the isolated WAL!
SUB_OUT="${WORK_DIR}/subscribe.jsonl"
AEROSPACE_SOCKET="${SOCK_PATH}" "${CLI_BIN}" subscribe focused-workspace-changed >"${SUB_OUT}" &
SUB_PID=$!
wait_for_condition "subscribe initial snapshot" 30 grep -q "focused-workspace-changed" "${SUB_OUT}"
AEROSPACE_SOCKET="${SOCK_PATH}" "${CLI_BIN}" workspace 2
wait_for_condition "subscribe workspace 2 event" 30 grep -q '"workspace":"2"' "${SUB_OUT}"
kill -TERM "${SUB_PID}" 2>/dev/null || true
wait "${SUB_PID}" 2>/dev/null || true
SUB_PID=""

# Assert isolated WAL actually exists with parked windows BEFORE sending SIGKILL!
wait_for_condition "isolated WAL created with corner-parked windows" 40 test -s "${WAL_PATH}"

echo "==> 5. Exercising SIGKILL watchdog recovery convergence & onscreen window restoration"
kill -KILL "${DAEMON_PID}"
DAEMON_PID=""

wait_for_condition "watchdog clears isolated WAL after SIGKILL" 60 test ! -f "${WAL_PATH}"
wait_for_condition "TextEdit fixture windows restored onscreen with non-parked bounds" 60 check_fixtures_onscreen

echo "L5 macOS E2E: PASS"
