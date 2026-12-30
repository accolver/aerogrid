# Windows native validation

Status: **active development / unsigned per-user preview**.
All automated E2E runs use isolated Named Pipes, temporary configs, and temporary
recovery journals (`recovery.json`). Never terminate a user's live AeroGrid daemon
by process name during testing.

## Build, MSI packaging & portable ZIP

AeroGrid ships two distinct Windows packaging modes audited by `cargo xtask bundle-windows`:

| Package | Scope | Manifest | Signing | Output |
| --- | --- | --- | --- | --- |
| Per-user MSI (default) | `Scope="perUser"` (`%LOCALAPPDATA%\Programs\AeroGrid`) | External `aerogrid-daemon.exe.manifest` (`PerMonitorV2`, `uiAccess="false"`) | Unsigned dev/preview (no Authenticode cert configured yet) | `AeroGrid-<ver>-x64.msi` + `.sha256` |
| Portable ZIP | Standalone folder | External `aerogrid-daemon.exe.manifest` (`PerMonitorV2`, `uiAccess="false"`) | Unsigned | `AeroGrid-<ver>-x64-portable.zip` + `.sha256` |
| Per-machine UIAccess MSI (`--ui-access`) | `Scope="perMachine"` (`%ProgramFiles%\AeroGrid`) | Embedded PE `RT_MANIFEST` (`PerMonitorV2`, `uiAccess="true"`) | **Required** (`--sign-thumbprint` or `--sign-pfx`; `--allow-unsigned-dev` for validation only) | `AeroGrid-<ver>-x64-uiaccess.msi` + `.sha256` |

### Local build commands

```powershell
# Validate WiX source and manifest without building
cargo xtask bundle-windows --dry-run

# Build release portable ZIP (no WiX required)
cargo xtask bundle-windows --release --portable-zip --out-dir dist\windows

# Build release per-user MSI (requires WiX Toolset v5/v6/v7)
cargo xtask bundle-windows --release --out-dir dist\windows
```

CI builds and audits the portable ZIP + manifest on every `windows-latest` run in
[`.github/workflows/ci.yml`](.github/workflows/ci.yml). Tag pushes (`v*`) and manual
dispatches build both the per-user MSI and portable ZIP with SHA-256 verification via
[`.github/workflows/windows-package.yml`](.github/workflows/windows-package.yml).

## Same-version MSI upgrades

Both `packaging/windows/aerogrid.wxs` and `packaging/windows/aerogrid-uiaccess.wxs`
declare `AllowSameVersionUpgrades="yes"` on `<MajorUpgrade>`. Rebuilt MSIs with the
same `Version` (for example iterative `0.3.1` preview builds) upgrade cleanly in place
without requiring manual uninstall first. Downgrades remain blocked by
`DowngradeErrorMessage`.

## Manifest audit

Before shipping or testing any Windows build, confirm the manifest contains:

- `PerMonitorV2` DPI awareness
- `<dpiAware>true/pm</dpiAware>`
- `level="asInvoker"`
- `uiAccess="false"` (and **never** `uiAccess="true"`) for per-user MSI and portable ZIP builds

`cargo xtask bundle-windows`, CI, and `tests/e2e/windows/run_e2e.ps1` all strip XML
comments before enforcing these assertions.

## Logging & startup WAL recovery

- **Rotating file log:** `%LOCALAPPDATA%\AeroGrid\aerogrid.log` (when running builds
  with rotating Windows file logging enabled). Check this file first when diagnosing
  startup errors, hook registration failures, or shell COM fallbacks.
- **Startup WAL recovery sweep:** On startup, the daemon sweeps any leftover
  `recovery.json` left by a prior crash so hidden/minimized windows are restored before
  normal tiling resumes.
- **Watchdog recovery:** Normal launches spawn `aerogrid-daemon.exe --watchdog
  --parent-pid <pid> --wal-path <path>`, which waits on the parent process handle and
  runs recovery if the parent exits unexpectedly while `recovery.json` exists.

## Real-OS E2E harness

Run the PowerShell 5.1-compatible smoke harness documented in
[tests/e2e/windows/README.md](tests/e2e/windows/README.md):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tests\e2e\windows\run_e2e.ps1 -BinDir target\release
```

It validates:

1. Binary discovery and `PerMonitorV2` / `uiAccess="false"` manifest audit.
2. Isolated Named Pipe IPC (`list-monitors`, `list-workspaces --all`, `list-windows --all`).
3. Workspace switching (`workspace 3`, `workspace 1`) with a 600 ms stability check
   to ensure focus does not bounce back after hide transitions.
4. Watchdog crash recovery using `Stop-Process -Id <test-pid> -Force` and verifying
   clean watchdog exit with no stale `recovery.json`.
5. Presence of `%LOCALAPPDATA%\AeroGrid\aerogrid.log` (enforced with `-RequireLog`).

## Known limitations

- **Unsigned per-user builds & UIPI:** Official release binaries are not yet
  Authenticode-signed. Per-user MSI and portable ZIP builds run at Medium IL with
  `uiAccess="false"` and gracefully skip elevated (High IL / Admin) windows.
- **Build-gated `IApplicationView::SetCloak`:** Undocumented vtable dispatch is only
  allowed on explicitly verified Windows 10/11 builds (`19045`, `22000`, `22621`,
  `22631`, `26100`). Unverified or newer builds (such as Insider/preview build `26300`)
  do **not** dispatch `SetCloak` and rely on conservative fallback strategies.
- **No automated release signing / notarization yet:** `.github/workflows/windows-package.yml`
  currently produces unsigned per-user artifacts for validation. Enabling signed
  `--ui-access` releases requires provisioning an EV/OV code-signing certificate or
  trusted signing service in CI.
- **Manual UI validation still required:** Physical hotkey chords, European `AltGr`
  layouts, mixed-DPI multi-monitor moves, auto-hide taskbars, D3D fullscreen games,
  and Explorer restarts still require real-desktop verification alongside the headless
  smoke harness.
