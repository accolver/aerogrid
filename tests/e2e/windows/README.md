# Windows Real-OS E2E Smoke Test Harness

This harness runs an isolated smoke test against real Windows 10/11 binaries (`aerogrid.exe` and `aerogrid-daemon.exe`) without disturbing an active AeroGrid daemon or writing to `HKCU\...\Run`.

Compatible with **Windows PowerShell 5.1** and PowerShell 7+.

## What it checks

1. **Binary discovery & manifest audit** — Verifies `aerogrid.exe`, `aerogrid-daemon.exe`, and the Win32 assembly manifest (`PerMonitorV2`, `<dpiAware>true/pm</dpiAware>`, `level="asInvoker"`, `uiAccess="false"`, and no `uiAccess="true"`).
2. **Isolated Named Pipe IPC (`--no-watchdog`)** — Launches a temporary daemon using a unique `\\.\pipe\aerogrid-e2e-<guid>`, temp `aerogrid.toml` (`start-at-login = false`), and temp `recovery-ipc.json`, then exercises:
   - `list-monitors`
   - `list-workspaces --all`
   - `list-windows --all`
   - `workspace 3` and `workspace 1`, verifying `list-workspaces --focused` stays on the target workspace after 600 ms (catches hide-transition focus bounce-back).
3. **Watchdog crash recovery** — Launches a second isolated daemon with watchdog enabled, switches to workspace `2`, force-kills **only** that test daemon's PID (`Stop-Process -Id <pid> -Force`), and asserts the watchdog exits cleanly with no stale `recovery-wd.json`.
4. **Daemon log check** — Reports `%LOCALAPPDATA%\AeroGrid\aerogrid.log` when present. Skips gracefully on pre-logging builds unless `-RequireLog` is passed.

All tracked test PIDs, environment overrides (`AEROGRID_SOCKET`), and temporary directories are cleaned up in a `try { ... } finally { ... }` block.

## Usage

```powershell
# Auto-discover binaries from target\release, target\debug, or %LOCALAPPDATA%\Programs\AeroGrid
powershell -NoProfile -ExecutionPolicy Bypass -File tests\e2e\windows\run_e2e.ps1

# Test a specific build directory and require the rotating daemon log
powershell -NoProfile -ExecutionPolicy Bypass -File tests\e2e\windows\run_e2e.ps1 `
    -BinDir target\release `
    -RequireLog

# Skip the forced-kill watchdog phase
powershell -NoProfile -ExecutionPolicy Bypass -File tests\e2e\windows\run_e2e.ps1 `
    -SkipWatchdogTest
```

## Syntax check (safe to run while AeroGrid is live)

```powershell
$errors = $null
[System.Management.Automation.Language.Parser]::ParseFile(
    (Resolve-Path tests\e2e\windows\run_e2e.ps1).Path,
    [ref]$null,
    [ref]$errors
) | Out-Null
if ($errors.Count -gt 0) { $errors; exit 1 }
```
