<#
.SYNOPSIS
    Real-OS Windows end-to-end smoke test harness for AeroGrid.

.DESCRIPTION
    Verifies AeroGrid Windows binaries, audits the Win32 assembly manifest
    (PerMonitorV2 + uiAccess="false"), launches an isolated test daemon over a
    private Named Pipe and WAL path (never touching a live user AeroGrid daemon),
    exercises real Named Pipe CLI round-trips including workspace switching
    without focus bounce-back, runs a watchdog crash-recovery check using
    Stop-Process -Force on the isolated test daemon PID only, and optionally
    verifies %LOCALAPPDATA%\AeroGrid\aerogrid.log.

    Compatible with Windows PowerShell 5.1 and PowerShell 7+.

.PARAMETER BinDir
    Directory containing aerogrid.exe and aerogrid-daemon.exe. Auto-discovered
    from target\release, target\debug, or %LOCALAPPDATA%\Programs\AeroGrid when omitted.

.PARAMETER CliPath
    Explicit path to aerogrid.exe.

.PARAMETER DaemonPath
    Explicit path to aerogrid-daemon.exe.

.PARAMETER SkipWatchdogTest
    Skip the isolated watchdog crash-recovery check.

.PARAMETER RequireLog
    Fail instead of skipping/warning if %LOCALAPPDATA%\AeroGrid\aerogrid.log does not exist.

.PARAMETER TimeoutSeconds
    Timeout in seconds for IPC readiness and watchdog exit waits. Default: 15.
#>
[CmdletBinding()]
param(
    [string]$BinDir,
    [string]$CliPath,
    [string]$DaemonPath,
    [switch]$SkipWatchdogTest,
    [switch]$RequireLog,
    [int]$TimeoutSeconds = 15
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:Results = New-Object System.Collections.Generic.List[object]

function Add-CheckResult {
    param(
        [string]$Name,
        [string]$Status,
        [string]$Detail
    )
    $entry = New-Object PSObject -Property @{
        Name   = $Name
        Status = $Status
        Detail = $Detail
    }
    $script:Results.Add($entry)
    Write-Host ("[{0}] {1}: {2}" -f $Status, $Name, $Detail)
}

function Find-AeroGridBinaries {
    param(
        [string]$HintDir,
        [string]$ExplicitCli,
        [string]$ExplicitDaemon
    )
    $repoRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
    $candidates = New-Object System.Collections.Generic.List[string]
    if (-not [string]::IsNullOrWhiteSpace($HintDir)) {
        $candidates.Add($HintDir)
    } else {
        $candidates.Add((Join-Path $repoRoot 'target\release'))
        $candidates.Add((Join-Path $repoRoot 'target\debug'))
        if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
            $candidates.Add((Join-Path $env:LOCALAPPDATA 'Programs\AeroGrid'))
        }
    }

    $resolvedCli = $ExplicitCli
    $resolvedDaemon = $ExplicitDaemon
    $resolvedDir = $null

    foreach ($dir in $candidates) {
        $c = if ([string]::IsNullOrWhiteSpace($resolvedCli)) { Join-Path $dir 'aerogrid.exe' } else { $resolvedCli }
        $d = if ([string]::IsNullOrWhiteSpace($resolvedDaemon)) { Join-Path $dir 'aerogrid-daemon.exe' } else { $resolvedDaemon }
        if ((Test-Path -LiteralPath $c) -and (Test-Path -LiteralPath $d)) {
            $resolvedCli = (Resolve-Path -LiteralPath $c).Path
            $resolvedDaemon = (Resolve-Path -LiteralPath $d).Path
            $resolvedDir = Split-Path -Parent $resolvedDaemon
            break
        }
    }

    if ([string]::IsNullOrWhiteSpace($resolvedCli) -or -not (Test-Path -LiteralPath $resolvedCli)) {
        throw 'Could not locate aerogrid.exe. Pass -BinDir or -CliPath.'
    }
    if ([string]::IsNullOrWhiteSpace($resolvedDaemon) -or -not (Test-Path -LiteralPath $resolvedDaemon)) {
        throw 'Could not locate aerogrid-daemon.exe. Pass -BinDir or -DaemonPath.'
    }

    return @{
        CliPath    = $resolvedCli
        DaemonPath = $resolvedDaemon
        BinDir     = $resolvedDir
        RepoRoot   = $repoRoot
    }
}

function Test-WindowsManifest {
    param(
        [string]$BinDir,
        [string]$RepoRoot
    )
    $candidates = @(
        (Join-Path $BinDir 'aerogrid-daemon.exe.manifest'),
        (Join-Path $BinDir 'aerogrid.exe.manifest'),
        (Join-Path $RepoRoot 'packaging\windows\aerogrid.exe.manifest')
    )
    $manifestPath = $null
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate) {
            $manifestPath = $candidate
            break
        }
    }
    if ($null -eq $manifestPath) {
        throw 'No Win32 assembly manifest found alongside binaries or in packaging\windows\aerogrid.exe.manifest.'
    }

    $raw = Get-Content -LiteralPath $manifestPath -Raw
    $cleaned = [regex]::Replace($raw, '<!--.*?-->', '', 'Singleline')

    if ($cleaned -notmatch 'PerMonitorV2') {
        throw "Manifest missing PerMonitorV2: $manifestPath"
    }
    if ($cleaned -notmatch '<dpiAware>true/pm</dpiAware>') {
        throw "Manifest missing <dpiAware>true/pm</dpiAware>: $manifestPath"
    }
    if ($cleaned -notmatch 'level="asInvoker"') {
        throw "Manifest missing level=`"asInvoker`": $manifestPath"
    }
    if ($cleaned -notmatch 'uiAccess="false"') {
        throw "Manifest missing uiAccess=`"false`": $manifestPath"
    }
    if ($cleaned -match 'uiAccess="true"') {
        throw "Manifest must NOT declare uiAccess=`"true`" for per-user/portable E2E: $manifestPath"
    }

    Add-CheckResult -Name 'Manifest audit' -Status 'PASS' -Detail ("$manifestPath (PerMonitorV2, uiAccess=false)")
}

function Invoke-AeroCli {
    param(
        [string]$CliPath,
        [string[]]$Arguments
    )
    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $CliPath @Arguments 2>&1
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevPref
    }
    $text = ($output | ForEach-Object { $_.ToString() }) -join "`n"
    return @{
        ExitCode = $code
        Output   = $text.Trim()
    }
}

function Wait-ForIpcReady {
    param(
        [string]$CliPath,
        [int]$TimeoutSec,
        [System.Diagnostics.Process]$DaemonProc
    )
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        if ($DaemonProc.HasExited) {
            throw ("Test daemon exited prematurely with code {0}" -f $DaemonProc.ExitCode)
        }
        $res = Invoke-AeroCli -CliPath $CliPath -Arguments @('list-monitors')
        if ($res.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($res.Output)) {
            return $res.Output
        }
        Start-Sleep -Milliseconds 150
    }
    throw ("Timed out after {0}s waiting for AeroGrid Named Pipe IPC readiness." -f $TimeoutSec)
}

function Get-ChildWatchdogPids {
    param([int]$ParentPid)
    $pids = New-Object System.Collections.Generic.List[int]
    try {
        $procs = Get-CimInstance -ClassName Win32_Process -Filter ("ParentProcessId = {0}" -f $ParentPid) -ErrorAction Stop
        foreach ($p in $procs) {
            if ($null -ne $p.CommandLine -and $p.CommandLine -match '--watchdog') {
                $pids.Add([int]$p.ProcessId)
            }
        }
    } catch {
        # Best-effort lookup only.
    }
    return $pids.ToArray()
}

function Register-TrackedProcess {
    param(
        [System.Collections.Generic.List[hashtable]]$List,
        [int]$ProcessId
    )
    if ($ProcessId -le 0) {
        return
    }
    $proc = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if ($null -ne $proc) {
        $startTime = $null
        try { $startTime = $proc.StartTime } catch { }
        $List.Add(@{
            Id        = $ProcessId
            Name      = $proc.ProcessName
            StartTime = $startTime
        })
    }
}

function Stop-TrackedProcess {
    param(
        [hashtable]$Entry
    )
    if ($null -eq $Entry -or $Entry.Id -le 0) {
        return
    }
    $proc = Get-Process -Id $Entry.Id -ErrorAction SilentlyContinue
    if ($null -eq $proc) {
        return
    }
    if ($proc.ProcessName -ne $Entry.Name) {
        return
    }
    if ($null -ne $Entry.StartTime) {
        try {
            if ($proc.StartTime -ne $Entry.StartTime) {
                return
            }
        } catch {
            return
        }
    }
    Stop-Process -Id $Entry.Id -Force -ErrorAction SilentlyContinue
    try {
        $proc.WaitForExit(3000) | Out-Null
    } catch {
        # Ignore race when process already exited.
    }
}

$originalSocketEnv = $env:AEROGRID_SOCKET
$tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("aerogrid-e2e-" + [guid]::NewGuid().ToString('N'))
$trackedProcs = New-Object System.Collections.Generic.List[hashtable]
$exitCode = 0

try {
    New-Item -ItemType Directory -Force -Path $tempDir | Out-Null

    $bins = Find-AeroGridBinaries -HintDir $BinDir -ExplicitCli $CliPath -ExplicitDaemon $DaemonPath
    Add-CheckResult -Name 'Binary discovery' -Status 'PASS' -Detail ("cli={0}; daemon={1}" -f $bins.CliPath, $bins.DaemonPath)

    Test-WindowsManifest -BinDir $bins.BinDir -RepoRoot $bins.RepoRoot

    $configPath = Join-Path $tempDir 'aerogrid.toml'
    $configContent = @"
start-at-login = false
automatically-unhide-macos-hidden-apps = false
"@
    Set-Content -LiteralPath $configPath -Value $configContent -Encoding UTF8

    # Phase 1: Isolated IPC round-trips & workspace focus stability (--no-watchdog)
    $ipcGuid = [guid]::NewGuid().ToString('N').Substring(0, 12)
    $ipcPipe = "\\.\pipe\aerogrid-e2e-$ipcGuid"
    $ipcWal = Join-Path $tempDir 'recovery-ipc.json'
    $ipcStdout = Join-Path $tempDir 'daemon-ipc.stdout.log'
    $ipcStderr = Join-Path $tempDir 'daemon-ipc.stderr.log'
    $env:AEROGRID_SOCKET = $ipcPipe

    $daemonArgs = @(
        '--backend', 'windows',
        '--config-path', ('"{0}"' -f $configPath),
        '--socket', ('"{0}"' -f $ipcPipe),
        '--wal-path', ('"{0}"' -f $ipcWal),
        '--no-watchdog'
    )
    $ipcProc = Start-Process -FilePath $bins.DaemonPath -ArgumentList $daemonArgs -PassThru -WindowStyle Hidden -RedirectStandardOutput $ipcStdout -RedirectStandardError $ipcStderr
    Register-TrackedProcess -List $trackedProcs -ProcessId $ipcProc.Id
    $ipcEntry = $trackedProcs[$trackedProcs.Count - 1]

    $monitorsOut = Wait-ForIpcReady -CliPath $bins.CliPath -TimeoutSec $TimeoutSeconds -DaemonProc $ipcProc
    Add-CheckResult -Name 'IPC list-monitors' -Status 'PASS' -Detail ($monitorsOut -replace "`r?`n", ' | ')

    $wsAll = Invoke-AeroCli -CliPath $bins.CliPath -Arguments @('list-workspaces', '--all')
    if ($wsAll.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($wsAll.Output)) {
        throw ("list-workspaces --all failed (exit={0}): {1}" -f $wsAll.ExitCode, $wsAll.Output)
    }
    Add-CheckResult -Name 'IPC list-workspaces --all' -Status 'PASS' -Detail ($wsAll.Output -replace "`r?`n", ', ')

    $winAll = Invoke-AeroCli -CliPath $bins.CliPath -Arguments @('list-windows', '--all')
    if ($winAll.ExitCode -ne 0) {
        throw ("list-windows --all failed (exit={0}): {1}" -f $winAll.ExitCode, $winAll.Output)
    }
    $winCount = if ([string]::IsNullOrWhiteSpace($winAll.Output)) { 0 } else { ($winAll.Output -split "`r?`n").Count }
    Add-CheckResult -Name 'IPC list-windows --all' -Status 'PASS' -Detail ("{0} window line(s)" -f $winCount)

    foreach ($targetWs in @('3', '1')) {
        $sw = Invoke-AeroCli -CliPath $bins.CliPath -Arguments @('workspace', $targetWs)
        if ($sw.ExitCode -ne 0) {
            throw ("workspace {0} failed (exit={1}): {2}" -f $targetWs, $sw.ExitCode, $sw.Output)
        }
        $focusedNow = Invoke-AeroCli -CliPath $bins.CliPath -Arguments @('list-workspaces', '--focused')
        if ($focusedNow.ExitCode -ne 0 -or $focusedNow.Output -ne $targetWs) {
            throw ("Expected focused workspace '{0}' immediately after switch, got '{1}' (exit={2})" -f $targetWs, $focusedNow.Output, $focusedNow.ExitCode)
        }
        # Confirm focus does NOT bounce back after the hide-transition settle window.
        Start-Sleep -Milliseconds 600
        $focusedLater = Invoke-AeroCli -CliPath $bins.CliPath -Arguments @('list-workspaces', '--focused')
        if ($focusedLater.ExitCode -ne 0 -or $focusedLater.Output -ne $targetWs) {
            throw ("Workspace focus bounced back! Expected '{0}' after 600ms, got '{1}' (exit={2})" -f $targetWs, $focusedLater.Output, $focusedLater.ExitCode)
        }
        Add-CheckResult -Name ("Workspace switch -> {0} (no bounce)" -f $targetWs) -Status 'PASS' -Detail ("focused remained '{0}' after 600ms" -f $focusedLater.Output)
    }

    Stop-TrackedProcess -Entry $ipcEntry

    # Phase 2: Watchdog crash-recovery check (forced kill of test daemon PID only)
    if ($SkipWatchdogTest) {
        Add-CheckResult -Name 'Watchdog crash recovery' -Status 'SKIP' -Detail 'Skipped via -SkipWatchdogTest'
    } else {
        $wdGuid = [guid]::NewGuid().ToString('N').Substring(0, 12)
        $wdPipe = "\\.\pipe\aerogrid-e2e-wd-$wdGuid"
        $wdWal = Join-Path $tempDir 'recovery-wd.json'
        $wdStdout = Join-Path $tempDir 'daemon-wd.stdout.log'
        $wdStderr = Join-Path $tempDir 'daemon-wd.stderr.log'
        $env:AEROGRID_SOCKET = $wdPipe

        $wdArgs = @(
            '--backend', 'windows',
            '--config-path', ('"{0}"' -f $configPath),
            '--socket', ('"{0}"' -f $wdPipe),
            '--wal-path', ('"{0}"' -f $wdWal)
        )
        $wdProc = Start-Process -FilePath $bins.DaemonPath -ArgumentList $wdArgs -PassThru -WindowStyle Hidden -RedirectStandardOutput $wdStdout -RedirectStandardError $wdStderr
        Register-TrackedProcess -List $trackedProcs -ProcessId $wdProc.Id

        Wait-ForIpcReady -CliPath $bins.CliPath -TimeoutSec $TimeoutSeconds -DaemonProc $wdProc | Out-Null

        # Give watchdog child process a brief moment to spawn.
        $watchdogPids = New-Object System.Collections.Generic.List[int]
        $wdWaitDeadline = (Get-Date).AddSeconds(3)
        while ((Get-Date) -lt $wdWaitDeadline) {
            $watchdogPids = @(Get-ChildWatchdogPids -ParentPid $wdProc.Id)
            if ($watchdogPids.Count -gt 0) {
                break
            }
            Start-Sleep -Milliseconds 100
        }
        foreach ($wp in $watchdogPids) {
            Register-TrackedProcess -List $trackedProcs -ProcessId $wp
        }
        if ($watchdogPids.Count -eq 0) {
            Add-CheckResult -Name 'Watchdog spawn' -Status 'WARN' -Detail 'No --watchdog child detected before crash (may not be spawned in this build)'
        } else {
            Add-CheckResult -Name 'Watchdog spawn' -Status 'PASS' -Detail ("watchdog PID(s): {0}" -f ($watchdogPids -join ', '))
        }

        # Switch workspaces once so any managed state is exercised, then force-kill ONLY test daemon PID.
        $swWd = Invoke-AeroCli -CliPath $bins.CliPath -Arguments @('workspace', '2')
        if ($swWd.ExitCode -ne 0) {
            throw ("Watchdog-phase workspace 2 failed (exit={0}): {1}" -f $swWd.ExitCode, $swWd.Output)
        }

        Stop-Process -Id $wdProc.Id -Force
        $wdProc.WaitForExit(5000) | Out-Null

        # Wait for all tracked watchdog children to complete recovery and exit.
        $exitDeadline = (Get-Date).AddSeconds($TimeoutSeconds)
        while ((Get-Date) -lt $exitDeadline) {
            $stillAlive = @($watchdogPids | Where-Object { $null -ne (Get-Process -Id $_ -ErrorAction SilentlyContinue) })
            if ($stillAlive.Count -eq 0) {
                break
            }
            Start-Sleep -Milliseconds 150
        }
        $stragglers = @($watchdogPids | Where-Object { $null -ne (Get-Process -Id $_ -ErrorAction SilentlyContinue) })
        if ($stragglers.Count -gt 0) {
            throw ("Watchdog process(es) did not exit within {0}s after daemon SIGKILL: {1}" -f $TimeoutSeconds, ($stragglers -join ', '))
        }
        if (Test-Path -LiteralPath $wdWal) {
            throw ("Stale recovery WAL remained after watchdog exit: {0}" -f $wdWal)
        }
        Add-CheckResult -Name 'Watchdog crash recovery' -Status 'PASS' -Detail ("Test daemon PID {0} force-killed; watchdog exited and recovery.json is clean" -f $wdProc.Id)
    }

    # Phase 3: Rotating log file check (%LOCALAPPDATA%\AeroGrid\aerogrid.log)
    $logPath = if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) { $null } else { Join-Path $env:LOCALAPPDATA 'AeroGrid\aerogrid.log' }
    if ($null -ne $logPath -and (Test-Path -LiteralPath $logPath)) {
        $info = Get-Item -LiteralPath $logPath
        Add-CheckResult -Name 'Daemon log file' -Status 'PASS' -Detail ("{0} ({1} bytes, updated {2})" -f $logPath, $info.Length, $info.LastWriteTime.ToString('s'))
    } elseif ($RequireLog) {
        throw ("Required log file missing: {0}" -f $logPath)
    } else {
        Add-CheckResult -Name 'Daemon log file' -Status 'SKIP' -Detail ("Not found at {0} (pass -RequireLog to enforce)" -f $logPath)
    }
} catch {
    $exitCode = 1
    Add-CheckResult -Name 'E2E failure' -Status 'FAIL' -Detail $_.Exception.Message
} finally {
    foreach ($entry in $trackedProcs) {
        Stop-TrackedProcess -Entry $entry
    }
    if ($null -eq $originalSocketEnv) {
        Remove-Item Env:\AEROGRID_SOCKET -ErrorAction SilentlyContinue
    } else {
        $env:AEROGRID_SOCKET = $originalSocketEnv
    }
    if (Test-Path -LiteralPath $tempDir) {
        Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ''
Write-Host '=== Windows E2E Summary ==='
$script:Results | Format-Table -AutoSize
exit $exitCode
