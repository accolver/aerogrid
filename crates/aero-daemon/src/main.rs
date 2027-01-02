#![forbid(unsafe_code)]
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

//! `aerogrid-daemon` daemon binary entrypoint (`TDD.md §5.2, §6.2, §8.1, §10.2`).

use std::path::{Path, PathBuf};
use std::process::ExitCode as StdExitCode;

#[cfg(target_os = "linux")]
use aero_daemon::is_linux_pid_alive;
use aero_daemon::{
    current_os_boot_id, read_and_verify_wal, remove_wal_if_present, resolve_default_wal_path,
};
use aero_ipc::{PROTOCOL_VERSION_V2, RecoveryStatusReport};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum RequestedBackend {
    #[default]
    Auto,
    Mock,
    X11,
    Gnome,
    Kde,
    MacOs,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallBridgeFlag {
    Auto,
    Gnome,
    Kde,
}

#[derive(Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
struct DaemonCliFlags {
    help: bool,
    version: bool,
    config_path: Option<PathBuf>,
    socket_path: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    status_file: Option<PathBuf>,
    display: Option<String>,
    parent_pid: Option<u32>,
    backend: RequestedBackend,
    install_bridge: Option<InstallBridgeFlag>,
    resolve_conflicts: bool,
    dry_run: bool,
    read_only: bool,
    replace: bool,
    force: bool,
    recover_only: bool,
    watchdog_holds_lock: bool,
    watchdog: bool,
    no_watchdog: bool,
    no_ax_prompt: bool,
    compat_tmp_socket: bool,
}

fn parse_backend_value(val: &str) -> Result<RequestedBackend, String> {
    match val {
        "auto" => Ok(RequestedBackend::Auto),
        "mock" => Ok(RequestedBackend::Mock),
        "x11" => Ok(RequestedBackend::X11),
        "gnome" => Ok(RequestedBackend::Gnome),
        "kde" => Ok(RequestedBackend::Kde),
        "macos" => Ok(RequestedBackend::MacOs),
        "windows" => Ok(RequestedBackend::Windows),
        other => Err(format!(
            "unsupported --backend '{other}' (supported: auto, macos, x11, gnome, kde, windows, mock)"
        )),
    }
}

fn parse_install_bridge_value(val: &str) -> Result<InstallBridgeFlag, String> {
    match val {
        "auto" => Ok(InstallBridgeFlag::Auto),
        "gnome" => Ok(InstallBridgeFlag::Gnome),
        "kde" => Ok(InstallBridgeFlag::Kde),
        other => Err(format!(
            "unsupported --install-bridge '{other}' (supported: auto, gnome, kde)"
        )),
    }
}

#[allow(clippy::too_many_lines)]
fn parse_daemon_flags(args: &[String]) -> Result<DaemonCliFlags, String> {
    let mut flags = DaemonCliFlags::default();
    if let Ok(env_backend) = std::env::var("AEROGRID_BACKEND")
        && !env_backend.is_empty()
    {
        flags.backend = parse_backend_value(&env_backend)?;
    }

    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "-h" | "--help" => {
                if args.len() != 1 {
                    return Err("unexpected extra arguments alongside --help".to_owned());
                }
                flags.help = true;
            }
            "-v" | "--version" => {
                if args.len() != 1 {
                    return Err("unexpected extra arguments alongside --version".to_owned());
                }
                flags.version = true;
            }
            "--config-path" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "--config-path requires a file path".to_owned())?;
                flags.config_path = Some(PathBuf::from(val));
            }
            "--socket" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "--socket requires a path".to_owned())?;
                flags.socket_path = Some(PathBuf::from(val));
            }
            "--wal-path" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "--wal-path requires a path".to_owned())?;
                flags.wal_path = Some(PathBuf::from(val));
            }
            "--status-file" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "--status-file requires a path".to_owned())?;
                flags.status_file = Some(PathBuf::from(val));
            }
            "--display" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "--display requires an X11 display string".to_owned())?;
                flags.display = Some(val.clone());
            }
            "--parent-pid" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "--parent-pid requires a numeric PID".to_owned())?;
                let pid = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --parent-pid '{val}'"))?;
                flags.parent_pid = Some(pid);
            }
            "--backend" => {
                idx += 1;
                let val = args.get(idx).ok_or_else(|| {
                    "--backend requires one of: auto, macos, x11, gnome, kde, windows, mock"
                        .to_owned()
                })?;
                flags.backend = parse_backend_value(val)?;
            }
            "--install-bridge" => {
                idx += 1;
                let val = args.get(idx).ok_or_else(|| {
                    "--install-bridge requires one of: auto, gnome, kde".to_owned()
                })?;
                flags.install_bridge = Some(parse_install_bridge_value(val)?);
            }
            "--resolve-conflicts" => flags.resolve_conflicts = true,
            "--dry-run" => flags.dry_run = true,
            "--read-only" => flags.read_only = true,
            "--mock-backend" => flags.backend = RequestedBackend::Mock,
            "--replace" => flags.replace = true,
            "--force" => flags.force = true,
            "--recover-only" => flags.recover_only = true,
            "--watchdog-holds-lock" => flags.watchdog_holds_lock = true,
            "--watchdog" => flags.watchdog = true,
            "--no-watchdog" => flags.no_watchdog = true,
            "--no-ax-prompt" => flags.no_ax_prompt = true,
            "--compat-tmp-socket" => flags.compat_tmp_socket = true,
            // macOS LaunchServices passes legacy `-psn_0_<id>` when opening `.app` bundles (`H5`).
            other if other.starts_with("-psn_") => {}
            other => {
                return Err(format!(
                    "unknown or invalid daemon arguments starting at '{other}'"
                ));
            }
        }
        idx += 1;
    }
    Ok(flags)
}

fn run_args(args: &[String]) -> u8 {
    let flags = match parse_daemon_flags(args) {
        Ok(f) => f,
        Err(err) => {
            #[cfg(target_os = "windows")]
            {
                init_windows_daemon_log();
                aero_daemon::win_log::log_event("ERROR", &format!("invalid CLI flags: {err}"));
            }
            eprintln!("ERROR: {err}");
            return 2;
        }
    };
    if flags.help {
        println!(
            "aerogrid-daemon {} (IPC v{PROTOCOL_VERSION_V2})\n\
             USAGE: aerogrid-daemon [--backend auto|macos|x11|gnome|kde|windows|mock] [--config-path <path>] [--socket <path>] \
             [--wal-path <path>] [--status-file <path>] [--display <d>] [--replace] [--force] [--read-only] \
             [--mock-backend] [--recover-only] [--install-bridge auto|gnome|kde] [--resolve-conflicts] [--dry-run] \
             [--watchdog] [--no-watchdog] [--no-ax-prompt] [--compat-tmp-socket]",
            env!("CARGO_PKG_VERSION")
        );
        return 0;
    }
    if flags.version {
        println!("aerogrid-daemon {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if let Some(target) = flags.install_bridge {
        return run_install_bridge(target, flags.resolve_conflicts, flags.dry_run);
    }
    if flags.watchdog {
        return run_watchdog(&flags);
    }
    if flags.recover_only {
        return run_recover_only(&flags, false);
    }
    dispatch_runtime(flags)
}

fn run_install_bridge(target: InstallBridgeFlag, resolve_conflicts: bool, dry_run: bool) -> u8 {
    #[cfg(target_os = "linux")]
    {
        use aero_backend_linux_wayland::WaylandBackendKind;
        use aero_backend_linux_wayland::install_bridge::{
            install_gnome_bridge, install_kde_bridge, resolve_xdg_data_home,
        };

        let resolved_kind = match target {
            InstallBridgeFlag::Gnome => WaylandBackendKind::Gnome,
            InstallBridgeFlag::Kde => WaylandBackendKind::Kde,
            InstallBridgeFlag::Auto => {
                if let Some(kind) = probe_wayland_compositor_sync() {
                    kind
                } else {
                    eprintln!(
                        "ERROR: could not detect a GNOME Shell or KDE Plasma 6 session on Session D-Bus \
                         (pass `gnome` or `kde` explicitly)"
                    );
                    return 2;
                }
            }
        };
        let data_home = match resolve_xdg_data_home() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("ERROR: cannot resolve XDG_DATA_HOME: {err}");
                return 2;
            }
        };
        let report = match resolved_kind {
            WaylandBackendKind::Gnome => {
                install_gnome_bridge(&data_home, resolve_conflicts, dry_run)
            }
            WaylandBackendKind::Kde => install_kde_bridge(&data_home, resolve_conflicts, dry_run),
        };
        match report {
            Ok(rep) => {
                let verb = if rep.dry_run {
                    "Would install"
                } else {
                    "Installed"
                };
                println!(
                    "{verb} {:?} Wayland bridge to {} ({} files)",
                    rep.target,
                    rep.install_dir.display(),
                    rep.files_written.len()
                );
                for note in rep.notes {
                    println!("  {note}");
                }
                0
            }
            Err(err) => {
                eprintln!("ERROR: install-bridge failed: {err}");
                2
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, resolve_conflicts, dry_run);
        eprintln!("ERROR: install-bridge is only applicable on Linux Wayland (GNOME/KDE)");
        2
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnixRuntimeMode {
    Mock,
    #[cfg(target_os = "linux")]
    X11,
    #[cfg(target_os = "linux")]
    Gnome,
    #[cfg(target_os = "linux")]
    Kde,
}

#[cfg_attr(not(any(unix, windows)), allow(clippy::needless_pass_by_value))]
fn dispatch_runtime(flags: DaemonCliFlags) -> u8 {
    match flags.backend {
        RequestedBackend::Mock => {
            #[cfg(unix)]
            {
                run_tokio_daemon(flags, UnixRuntimeMode::Mock)
            }
            #[cfg(windows)]
            {
                run_windows_tokio_daemon(flags, WindowsRuntimeMode::Mock)
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = flags;
                eprintln!("ERROR: mock daemon runtime is unsupported on this host");
                2
            }
        }
        RequestedBackend::X11 => run_x11_entry(flags),
        RequestedBackend::Gnome => run_wayland_entry(flags, true),
        RequestedBackend::Kde => run_wayland_entry(flags, false),
        RequestedBackend::MacOs => run_macos_entry(flags),
        RequestedBackend::Windows => run_windows_entry(flags),
        RequestedBackend::Auto => run_auto_entry(flags),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(clippy::needless_pass_by_value))]
fn run_wayland_entry(flags: DaemonCliFlags, is_gnome: bool) -> u8 {
    #[cfg(target_os = "linux")]
    {
        let mode = if is_gnome {
            UnixRuntimeMode::Gnome
        } else {
            UnixRuntimeMode::Kde
        };
        run_tokio_daemon(flags, mode)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (flags, is_gnome);
        eprintln!("ERROR: Linux Wayland backends (gnome/kde) are only available on Linux hosts");
        2
    }
}

#[cfg_attr(not(target_os = "macos"), allow(clippy::needless_pass_by_value))]
fn run_macos_entry(flags: DaemonCliFlags) -> u8 {
    #[cfg(target_os = "macos")]
    {
        run_macos_daemon(flags)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = flags;
        eprintln!("ERROR: macOS backend is only available on macOS hosts");
        2
    }
}

#[cfg_attr(not(target_os = "windows"), allow(clippy::needless_pass_by_value))]
fn run_windows_entry(flags: DaemonCliFlags) -> u8 {
    #[cfg(target_os = "windows")]
    {
        run_windows_tokio_daemon(flags, WindowsRuntimeMode::Windows)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = flags;
        eprintln!("ERROR: Windows backend is only available on Windows hosts");
        2
    }
}

#[cfg_attr(not(target_os = "linux"), allow(clippy::needless_pass_by_value))]
fn run_x11_entry(flags: DaemonCliFlags) -> u8 {
    #[cfg(target_os = "linux")]
    {
        run_tokio_daemon(flags, UnixRuntimeMode::X11)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = flags;
        eprintln!("ERROR: Linux X11 backend is only available on Linux hosts");
        2
    }
}

#[cfg(target_os = "linux")]
fn probe_wayland_compositor_sync() -> Option<aero_backend_linux_wayland::WaylandBackendKind> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(aero_backend_linux_wayland::detect::detect_wayland_compositor())
}

#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", target_os = "windows")),
    allow(clippy::needless_pass_by_value)
)]
fn run_auto_entry(flags: DaemonCliFlags) -> u8 {
    #[cfg(target_os = "linux")]
    {
        // Auto-detection precedence (`TDD.md §8.3`, `R2-H6`):
        // 1. Explicit `--display` always selects X11.
        // 2. Bounded `<= 1 s` Session D-Bus probe (`org.gnome.Shell` -> GNOME, `org.kde.KWin` -> KDE).
        // 3. `WAYLAND_DISPLAY` without GNOME/KDE -> explicit unsupported-compositor error (never launch X11 on XWayland!).
        // 4. `DISPLAY` -> X11.
        if flags.display.is_some() {
            return run_tokio_daemon(flags, UnixRuntimeMode::X11);
        }
        if let Some(kind) = probe_wayland_compositor_sync() {
            let mode = match kind {
                aero_backend_linux_wayland::WaylandBackendKind::Gnome => UnixRuntimeMode::Gnome,
                aero_backend_linux_wayland::WaylandBackendKind::Kde => UnixRuntimeMode::Kde,
            };
            return run_tokio_daemon(flags, mode);
        }
        if std::env::var("WAYLAND_DISPLAY").is_ok_and(|d| !d.is_empty()) {
            eprintln!(
                "ERROR: Wayland session detected (WAYLAND_DISPLAY is set) but neither GNOME Shell \
                 (org.gnome.Shell) nor KDE Plasma KWin (org.kde.KWin) owns the Session D-Bus \
                 (pass --backend x11 --display :<n> for pure X11 or --mock-backend for headless testing)"
            );
            return 2;
        }
        if std::env::var("DISPLAY").is_ok_and(|d| !d.is_empty()) {
            return run_tokio_daemon(flags, UnixRuntimeMode::X11);
        }
        eprintln!(
            "ERROR: neither Wayland (GNOME/KDE) nor DISPLAY is available (pass --display :<n> or --mock-backend)"
        );
        2
    }
    #[cfg(target_os = "macos")]
    {
        run_macos_daemon(flags)
    }
    #[cfg(target_os = "windows")]
    {
        run_windows_entry(flags)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = flags;
        eprintln!(
            "ERROR: native OS backend for this host lands in a later milestone; pass \
             --mock-backend for headless IPC/Brain operation"
        );
        2
    }
}

fn finish_recover_only(flags: &DaemonCliFlags, report: &RecoveryStatusReport) -> u8 {
    if report.ok {
        println!("{}", report.message);
    } else {
        eprintln!("ERROR: {}", report.message);
    }
    if let Some(ref status_path) = flags.status_file
        && let Ok(bytes) = report.to_json_bytes()
    {
        #[cfg(unix)]
        let write_res = aero_ipc::unix_sec::write_private_file_0600_atomic(status_path, &bytes);
        #[cfg(not(unix))]
        let write_res = std::fs::write(status_path, &bytes);
        if let Err(err) = write_res {
            eprintln!(
                "ERROR: failed to write recovery status file '{}': {err}",
                status_path.display()
            );
            return 2;
        }
    }
    u8::try_from(report.exit_code.clamp(0, 255)).unwrap_or(2)
}

#[cfg(unix)]
enum RecoveryLockGuardResult {
    Proceed(Option<std::os::fd::OwnedFd>),
    Refuse(String),
}

#[cfg(unix)]
fn check_and_acquire_recovery_lock(
    flags: &DaemonCliFlags,
    caller_holds_lock: bool,
    wal_daemon_pid: u32,
) -> RecoveryLockGuardResult {
    use aero_ipc::unix_sec::{
        SocketLockAttempt, is_unix_pid_alive, resolve_default_socket_path, try_acquire_socket_lock,
    };

    if flags.force {
        return RecoveryLockGuardResult::Proceed(None);
    }

    let sock = flags
        .socket_path
        .clone()
        .or_else(|| resolve_default_socket_path().ok());

    if let Some(ref sock_path) = sock {
        if std::os::unix::net::UnixStream::connect(sock_path).is_ok() {
            return RecoveryLockGuardResult::Refuse(format!(
                "refusing recover-only while aerogrid-daemon IPC socket '{}' is live (pass --force to override)",
                sock_path.display()
            ));
        }
        if caller_holds_lock {
            // Watchdog already verified parent death and holds `s.lock` exclusively (`C2`).
            return RecoveryLockGuardResult::Proceed(None);
        }
        return match try_acquire_socket_lock(sock_path) {
            Ok(SocketLockAttempt::Acquired(guard)) => RecoveryLockGuardResult::Proceed(Some(guard)),
            Ok(SocketLockAttempt::DirectoryMissing) => RecoveryLockGuardResult::Proceed(None),
            Ok(SocketLockAttempt::HeldByAnotherProcess) => RecoveryLockGuardResult::Refuse(
                "refusing recover-only while another aerogrid-daemon or watchdog instance holds s.lock \
                 (pass --force to override)"
                    .to_owned(),
            ),
            Err(_) => {
                if wal_daemon_pid != std::process::id() && is_unix_pid_alive(wal_daemon_pid) {
                    RecoveryLockGuardResult::Refuse(format!(
                        "refusing recover-only while aerogrid-daemon PID {wal_daemon_pid} appears alive \
                         (pass --force to override)"
                    ))
                } else {
                    RecoveryLockGuardResult::Proceed(None)
                }
            }
        };
    }

    if !caller_holds_lock
        && wal_daemon_pid != std::process::id()
        && is_unix_pid_alive(wal_daemon_pid)
    {
        return RecoveryLockGuardResult::Refuse(format!(
            "refusing recover-only while aerogrid-daemon PID {wal_daemon_pid} appears alive \
             (pass --force to override)"
        ));
    }
    RecoveryLockGuardResult::Proceed(None)
}

/// Validates WAL boot-ID / live-daemon guards and replays eligible recovery entries (`C2`, `C4`, `C5`).
///
/// Routes EVERY exit path through [`finish_recover_only`] so `--status-file` always receives the
/// real status and diagnostic message even on macOS `LaunchServices` `/usr/bin/open -g -n -W` launches.
#[allow(clippy::too_many_lines)]
fn run_recover_only(flags: &DaemonCliFlags, holds_lock_exclusively: bool) -> u8 {
    // On Linux Wayland (GNOME/KDE), recovery communicates directly with the compositor over D-Bus
    // and MUST NOT require `recovery.json` to exist while still unconditionally enforcing Guard 2
    // (`s.lock` + `s.sock`) (`TDD.md §10.2`, `R2-C5`).
    #[cfg(target_os = "linux")]
    {
        use aero_backend_linux_wayland::WaylandBackendKind;

        let wayland_target = match flags.backend {
            RequestedBackend::Gnome => Some(WaylandBackendKind::Gnome),
            RequestedBackend::Kde => Some(WaylandBackendKind::Kde),
            RequestedBackend::X11
            | RequestedBackend::Mock
            | RequestedBackend::MacOs
            | RequestedBackend::Windows => None,
            RequestedBackend::Auto => {
                if flags.display.is_some() {
                    None
                } else {
                    probe_wayland_compositor_sync()
                }
            }
        };
        if let Some(kind) = wayland_target {
            return run_wayland_recover_only(flags, holds_lock_exclusively, kind);
        }
    }

    let wal_path = match &flags.wal_path {
        Some(p) => p.clone(),
        None => match resolve_default_wal_path() {
            Ok(p) => p,
            Err(err) => {
                let rep = RecoveryStatusReport::error(
                    None,
                    0,
                    0,
                    0,
                    0,
                    format!("cannot resolve WAL path: {err}"),
                );
                return finish_recover_only(flags, &rep);
            }
        },
    };
    let doc = match read_and_verify_wal(&wal_path) {
        Ok(None) => {
            let rep =
                RecoveryStatusReport::ok(None, 0, 0, 0, "recover-only: no WAL found".to_owned());
            return finish_recover_only(flags, &rep);
        }
        Ok(Some(doc)) => doc,
        Err(err) => {
            let rep = RecoveryStatusReport::error(
                None,
                0,
                0,
                0,
                0,
                format!("WAL verification failed: {err}"),
            );
            return finish_recover_only(flags, &rep);
        }
    };

    // Guard 1: never replay a stale journal from an earlier OS boot against recycled IDs (`C2`).
    let live_boot_id = current_os_boot_id();
    #[cfg(target_os = "macos")]
    if let Some(rep) = macos_boot_error(&doc.payload, &live_boot_id) {
        return finish_recover_only(flags, &rep);
    }
    if !flags.force
        && doc.payload.os_boot_id != live_boot_id
        && doc.payload.os_boot_id != "os-boot-unknown"
    {
        let _ = remove_wal_if_present(&wal_path);
        let rep = RecoveryStatusReport::ok(
            Some(doc.payload.wal_seq),
            0,
            0,
            doc.payload.entries.len(),
            format!(
                "recover-only: discarded stale WAL from prior boot (wal_boot={}, live_boot={})",
                doc.payload.os_boot_id, live_boot_id
            ),
        );
        return finish_recover_only(flags, &rep);
    }

    // Guard 2: serialize against live daemons and concurrent manual recoveries via `s.lock` + `s.sock` (`C2`).
    #[cfg(unix)]
    let _manual_lock_guard = match check_and_acquire_recovery_lock(
        flags,
        holds_lock_exclusively || flags.watchdog_holds_lock,
        doc.payload.daemon_pid,
    ) {
        RecoveryLockGuardResult::Proceed(guard) => guard,
        RecoveryLockGuardResult::Refuse(reason) => {
            let rep = RecoveryStatusReport::error(Some(doc.payload.wal_seq), 0, 0, 0, 0, reason);
            return finish_recover_only(flags, &rep);
        }
    };
    #[cfg(target_os = "windows")]
    let _manual_lock_guard = match acquire_windows_recovery_lock(
        flags,
        holds_lock_exclusively || flags.watchdog_holds_lock,
    ) {
        Ok(guard) => guard,
        Err(reason) => {
            let rep = RecoveryStatusReport::error(Some(doc.payload.wal_seq), 0, 0, 0, 0, reason);
            return finish_recover_only(flags, &rep);
        }
    };
    #[cfg(not(any(unix, target_os = "windows")))]
    let _ = holds_lock_exclusively;

    let rep = execute_verified_wal_recovery(flags, &wal_path, &doc.payload);
    finish_recover_only(flags, &rep)
}

#[cfg(target_os = "windows")]
fn acquire_windows_recovery_lock(
    flags: &DaemonCliFlags,
    already_holds_lock: bool,
) -> Result<Option<aero_backend_windows::win32_util::SingleInstanceMutex>, String> {
    if flags.force || already_holds_lock {
        return Ok(None);
    }
    match aero_backend_windows::win32_util::SingleInstanceMutex::acquire() {
        Ok(aero_backend_windows::win32_util::SingleInstanceOutcome::Acquired(guard)) => {
            Ok(Some(guard))
        }
        Ok(aero_backend_windows::win32_util::SingleInstanceOutcome::AlreadyExists) => Err(
            "recover-only refused: another AeroGrid daemon or recovery instance is currently running (pass --force to override)".to_owned(),
        ),
        Err(err) => Err(format!(
            "recover-only refused: failed to acquire single-instance mutex: {err}"
        )),
    }
}

#[cfg(target_os = "macos")]
fn shutdown_entries(
    coordinator: &aero_daemon::PlanCoordinator,
    path: &Path,
) -> Vec<aero_platform::RecoveryEntry> {
    use aero_platform::HideMethod;
    let mut entries = coordinator.current_recovery_entries();
    if entries
        .iter()
        .any(|e| e.hide_method == HideMethod::MacMinimized)
    {
        let ok = read_and_verify_wal(path).ok().flatten().is_some_and(|doc| {
            doc.payload.entries == entries && consume_minimize_authority(path, &doc.payload).is_ok()
        });
        if !ok {
            for entry in &mut entries {
                if entry.hide_method == HideMethod::MacMinimized {
                    entry.hide_method = HideMethod::MacMinimizePending;
                }
            }
        }
    }
    entries
}

#[cfg(target_os = "macos")]
fn consume_minimize_authority(
    path: &Path,
    payload: &aero_daemon::WalPayload,
) -> Result<(), String> {
    use aero_daemon::{DiskWalWriter, WalDocument, WalWriter};
    use aero_platform::HideMethod;
    if !payload
        .entries
        .iter()
        .any(|e| e.hide_method == HideMethod::MacMinimized)
    {
        return Ok(());
    }
    if !aero_backend_macos::native::is_accessibility_trusted(false) {
        return Err("Accessibility required before consuming minimized window recovery".to_owned());
    }
    let mut next = payload.clone();
    next.wal_seq = next.wal_seq.saturating_add(1);
    for e in &mut next.entries {
        if e.hide_method == HideMethod::MacMinimized {
            e.hide_method = HideMethod::MacMinimizePending;
        }
    }
    let doc = WalDocument::seal(next).map_err(|e| e.to_string())?;
    DiskWalWriter::new(path.to_owned())
        .write_wal(&doc)
        .map_err(|e| e.to_string())
}

#[cfg(target_os = "macos")]
fn execute_macos_wal_recovery(
    wal_path: &Path,
    payload: &aero_daemon::wal::WalPayload,
) -> RecoveryStatusReport {
    use std::time::Duration;

    use aero_backend_macos::native::recover_macos_windows_from_wal;

    if let Err(reason) = consume_minimize_authority(wal_path, payload) {
        return RecoveryStatusReport::error(Some(payload.wal_seq), 0, 0, 0, 1, reason);
    }
    match recover_macos_windows_from_wal(&payload.entries, &[], Duration::from_millis(1500)) {
        Ok(outcome) => {
            if outcome.all_restored() {
                if let Err(err) = remove_wal_if_present(wal_path) {
                    return RecoveryStatusReport::error(
                        Some(payload.wal_seq),
                        outcome.restored,
                        outcome.skipped_visible,
                        outcome.skipped_stale_pid,
                        0,
                        format!("cannot clear recovered WAL: {err}"),
                    );
                }
            }
            let msg = format!(
                "recover-only: verified WAL seq={} (restored={}, skipped_visible={}, skipped_stale_pid={}, failed={})",
                payload.wal_seq,
                outcome.restored,
                outcome.skipped_visible,
                outcome.skipped_stale_pid,
                outcome.failed
            );
            if outcome.all_restored() {
                RecoveryStatusReport::ok(
                    Some(payload.wal_seq),
                    outcome.restored,
                    outcome.skipped_visible,
                    outcome.skipped_stale_pid,
                    msg,
                )
            } else {
                RecoveryStatusReport::error(
                    Some(payload.wal_seq),
                    outcome.restored,
                    outcome.skipped_visible,
                    outcome.skipped_stale_pid,
                    outcome.failed,
                    msg,
                )
            }
        }
        Err(err) => {
            // Preserve WAL untouched when Accessibility permission is denied (`H4`).
            RecoveryStatusReport::error(Some(payload.wal_seq), 0, 0, 0, payload.entries.len(), err)
        }
    }
}

fn execute_verified_wal_recovery(
    flags: &DaemonCliFlags,
    wal_path: &Path,
    payload: &aero_daemon::wal::WalPayload,
) -> RecoveryStatusReport {
    #[cfg(target_os = "linux")]
    {
        let recover = if flags.watchdog {
            aero_backend_linux_x11::icccm::recover_x11_windows_for_watchdog
        } else {
            aero_backend_linux_x11::recover_x11_windows_from_wal
        };
        let summary = recover(flags.display.as_deref(), &payload.entries);
        if summary.all_restored() {
            let _ = remove_wal_if_present(wal_path);
        }
        let msg = format!(
            "recover-only: verified WAL seq={} (restored={}, failed={})",
            payload.wal_seq, summary.restored, summary.failed
        );
        if summary.all_restored() {
            RecoveryStatusReport::ok(Some(payload.wal_seq), summary.restored, 0, 0, msg)
        } else {
            RecoveryStatusReport::error(
                Some(payload.wal_seq),
                summary.restored,
                0,
                0,
                summary.failed,
                msg,
            )
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = flags;
        execute_macos_wal_recovery(wal_path, payload)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = flags;
        let summary =
            aero_backend_windows::win32_util::restore_windows_from_wal_entries(&payload.entries);
        if summary.all_restored()
            && let Err(err) = remove_wal_if_present(wal_path)
        {
            return RecoveryStatusReport::error(
                Some(payload.wal_seq),
                summary.restored,
                0,
                0,
                0,
                format!("cannot clear recovered WAL: {err}"),
            );
        }
        let msg = format!(
            "recover-only: verified Windows WAL seq={} (restored={}, failed={})",
            payload.wal_seq, summary.restored, summary.failed
        );
        if summary.all_restored() {
            RecoveryStatusReport::ok(Some(payload.wal_seq), summary.restored, 0, 0, msg)
        } else {
            RecoveryStatusReport::error(
                Some(payload.wal_seq),
                summary.restored,
                0,
                0,
                summary.failed,
                msg,
            )
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (flags, wal_path);
        RecoveryStatusReport::ok(
            Some(payload.wal_seq),
            0,
            0,
            0,
            format!(
                "recover-only: verified WAL seq={} with {} tracked entries (native OS restore lands in platform milestones)",
                payload.wal_seq,
                payload.entries.len()
            ),
        )
    }
}

fn run_watchdog(flags: &DaemonCliFlags) -> u8 {
    #[cfg(target_os = "linux")]
    {
        use std::io::{ErrorKind, Read};
        use std::time::{Duration, Instant};

        use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};

        // Block on inherited stdin pipe until parent writes clean-exit byte `b'C'` OR dies (EOF).
        // Retry on `EINTR` so suspend/resume signals never kill the watchdog mid-session (`C5`).
        let mut buf = [0u8; 1];
        loop {
            match std::io::stdin().read(&mut buf) {
                Ok(1) if buf[0] == b'C' => return 0,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Ok(_) | Err(_) => break,
            }
        }

        // Parent died without clean-exit sentinel (`SIGKILL`/abort). Acquire non-blocking `s.lock`
        // with bounded retry to ride out Linux kernel FD-close ordering between pipe EOF and
        // `locks_remove_file(s.lock)` on SMP (`C5`, `L4`).
        let socket_path = match &flags.socket_path {
            Some(p) => p.clone(),
            None => match aero_ipc::unix_sec::resolve_default_socket_path() {
                Ok(p) => p,
                Err(_) => return 2,
            },
        };
        let (_retry_tx, retry_rx) = std::sync::mpsc::channel::<()>();
        let deadline = Instant::now() + Duration::from_millis(500);
        let min_grace_until = Instant::now() + Duration::from_millis(80);
        let _lock_guard = loop {
            match try_acquire_socket_lock(&socket_path) {
                Ok(SocketLockAttempt::Acquired(guard)) => break Some(guard),
                Ok(SocketLockAttempt::DirectoryMissing) => break None,
                Ok(SocketLockAttempt::HeldByAnotherProcess) => {
                    let parent_still_exiting = flags.parent_pid.is_some_and(is_linux_pid_alive);
                    let now = Instant::now();
                    if now >= deadline || (!parent_still_exiting && now >= min_grace_until) {
                        // A live replacement daemon holds `s.lock` -> stand down cleanly.
                        return 0;
                    }
                    let _ = retry_rx.recv_timeout(Duration::from_millis(10));
                }
                Err(_) => return 2,
            }
        };

        run_recover_only(flags, true)
    }
    #[cfg(target_os = "windows")]
    {
        let Some(parent_pid) = flags.parent_pid else {
            eprintln!("ERROR: --watchdog on Windows requires --parent-pid <pid>");
            return 2;
        };
        let wal_path = match &flags.wal_path {
            Some(p) => p.clone(),
            None => match resolve_default_wal_path() {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("ERROR: --watchdog cannot resolve WAL path: {err}");
                    return 2;
                }
            },
        };
        if let Err(err) = aero_backend_windows::win32_util::wait_for_parent_process_exit(parent_pid)
        {
            eprintln!("ERROR: --watchdog failed waiting on parent PID {parent_pid}: {err}");
            return 2;
        }
        if !wal_path.exists() {
            return 0;
        }
        run_recover_only(flags, false)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = flags;
        eprintln!("ERROR: --watchdog on this OS lands in its platform milestone");
        2
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn run_wayland_recover_only(
    flags: &DaemonCliFlags,
    holds_lock_exclusively: bool,
    kind: aero_backend_linux_wayland::WaylandBackendKind,
) -> u8 {
    use aero_backend_linux_wayland::WaylandBackendKind;
    use aero_backend_linux_wayland::detect::{GNOME_SHELL_BUS_NAME, KDE_KWIN_BUS_NAME};
    use aero_backend_linux_wayland::gnome::recover_gnome_via_dbus;
    use aero_backend_linux_wayland::kde::recover_kde_via_kwin_scripting;
    use aero_backend_linux_wayland::kglobalaccel::KGLOBALACCEL_BUS_NAME;

    let _manual_lock_guard = match check_and_acquire_recovery_lock(
        flags,
        holds_lock_exclusively || flags.watchdog_holds_lock,
        0,
    ) {
        RecoveryLockGuardResult::Proceed(guard) => guard,
        RecoveryLockGuardResult::Refuse(reason) => {
            let rep = RecoveryStatusReport::error(None, 0, 0, 0, 0, reason);
            return finish_recover_only(flags, &rep);
        }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let rep = RecoveryStatusReport::error(
                None,
                0,
                0,
                0,
                1,
                format!("failed initializing Tokio runtime for Wayland recovery: {err}"),
            );
            return finish_recover_only(flags, &rep);
        }
    };

    let wal_path = flags
        .wal_path
        .clone()
        .or_else(|| resolve_default_wal_path().ok());

    let rep = rt.block_on(async {
        let conn = match zbus::Connection::session().await {
            Ok(c) => c,
            Err(err) => {
                return RecoveryStatusReport::error(
                    None,
                    0,
                    0,
                    0,
                    1,
                    format!("cannot connect to Session D-Bus for Wayland recovery: {err}"),
                );
            }
        };
        match kind {
            WaylandBackendKind::Gnome => {
                match recover_gnome_via_dbus(&conn, GNOME_SHELL_BUS_NAME).await {
                    Ok(restored) => {
                        if let Some(ref wp) = wal_path {
                            let _ = remove_wal_if_present(wp);
                        }
                        RecoveryStatusReport::ok(
                            None,
                            usize::try_from(restored).unwrap_or(usize::MAX),
                            0,
                            0,
                            format!(
                                "recover-only (gnome): restored {restored} hidden windows via org.gnome.Shell"
                            ),
                        )
                    }
                    Err(err) => RecoveryStatusReport::error(None, 0, 0, 0, 1, err),
                }
            }
            WaylandBackendKind::Kde => {
                let state_dir = match aero_ipc::unix_sec::resolve_private_state_dir() {
                    Ok(d) => d,
                    Err(err) => {
                        return RecoveryStatusReport::error(
                            None,
                            0,
                            0,
                            0,
                            1,
                            format!("cannot resolve private state dir for KDE recovery: {err}"),
                        );
                    }
                };
                match recover_kde_via_kwin_scripting(
                    &conn,
                    KDE_KWIN_BUS_NAME,
                    KGLOBALACCEL_BUS_NAME,
                    &state_dir,
                )
                .await
                {
                    Ok((_script_id, cleaned_shortcuts)) => {
                        if let Some(ref wp) = wal_path {
                            let _ = remove_wal_if_present(wp);
                        }
                        RecoveryStatusReport::ok(
                            None,
                            0,
                            0,
                            0,
                            format!(
                                "recover-only (kde): executed KWin recovery script and cleaned {cleaned_shortcuts} KGlobalAccel shortcuts"
                            ),
                        )
                    }
                    Err(err) => RecoveryStatusReport::error(None, 0, 0, 0, 1, err),
                }
            }
        }
    });
    finish_recover_only(flags, &rep)
}

/// The serving task owns the lock between taking `unserved` and returning
/// `served`. On either shutdown path the lock outlives the runtime.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct WaylandSession {
    unserved: Option<aero_ipc::server::IpcServer>,
    served: Option<aero_ipc::unix_sec::HardenedSocketDir>,
}

#[cfg(unix)]
fn run_tokio_daemon(flags: DaemonCliFlags, mode: UnixRuntimeMode) -> u8 {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("ERROR: failed to initialize Tokio runtime: {err}");
            return 2;
        }
    };
    match mode {
        UnixRuntimeMode::Mock => rt.block_on(async move { run_mock_daemon_async(flags).await }),
        #[cfg(target_os = "linux")]
        UnixRuntimeMode::X11 => rt.block_on(async move { run_x11_daemon_async(flags).await }),
        #[cfg(target_os = "linux")]
        UnixRuntimeMode::Gnome | UnixRuntimeMode::Kde => {
            use aero_backend_linux_wayland::WaylandBackendKind;

            let kind = if mode == UnixRuntimeMode::Gnome {
                WaylandBackendKind::Gnome
            } else {
                WaylandBackendKind::Kde
            };
            let mut session = WaylandSession::default();
            let status = rt.block_on(run_wayland_daemon_async(flags, kind, &mut session));
            #[cfg(test)]
            let probe = runtime_lock_test::arm(&rt);
            // A blocking reload can still be waiting for EOF after actor
            // shutdown. Its only destination is the closed actor mailbox.
            // Bound the wait here, at process exit, after the WAL fence.
            rt.shutdown_timeout(std::time::Duration::from_millis(500));
            #[cfg(test)]
            runtime_lock_test::verify(probe);
            drop(session);
            status
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsRuntimeMode {
    Mock,
    Windows,
}

#[cfg(windows)]
fn init_windows_daemon_log() {
    if let Some(log_path) = aero_daemon::win_log::default_windows_log_path() {
        aero_daemon::win_log::init_log_file(log_path);
    }
}

#[cfg(windows)]
fn run_windows_tokio_daemon(flags: DaemonCliFlags, mode: WindowsRuntimeMode) -> u8 {
    init_windows_daemon_log();
    aero_daemon::win_log::log_event(
        "INFO",
        &format!(
            "aerogrid-daemon {} starting (mode={mode:?}, pid={})",
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        ),
    );
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let msg = format!("failed to initialize Tokio runtime: {err}");
            aero_daemon::win_log::log_event("ERROR", &msg);
            eprintln!("ERROR: {msg}");
            return 2;
        }
    };
    let status = match mode {
        WindowsRuntimeMode::Mock => rt.block_on(async move { run_mock_daemon_async(flags).await }),
        WindowsRuntimeMode::Windows => {
            rt.block_on(async move { run_windows_daemon_async(flags).await })
        }
    };
    rt.shutdown_timeout(std::time::Duration::from_millis(500));
    aero_daemon::win_log::log_event(
        "INFO",
        &format!("aerogrid-daemon exiting (status={status})"),
    );
    status
}

#[cfg(any(unix, windows))]
struct LoadedStartupConfig {
    synthesized: aero_config::SynthesizedConfig,
    inline_profiles: aero_daemon::brain::InlineRuleProfiles,
    resolved_path: Option<PathBuf>,
    content_hash: Option<[u8; 32]>,
}

#[cfg(any(unix, windows))]
fn load_startup_config(
    config_path: Option<&std::path::Path>,
    profile: aero_config::TargetProfile,
) -> Result<LoadedStartupConfig, String> {
    use aero_config::{ParseOptions, default_config, parse_config_str};
    use aero_daemon::{
        ConfigDiscovery, brain::InlineRuleProfiles, discover_config_file_from_env,
        should_merge_defaults_for_disk_path,
    };

    let mut opts = ParseOptions {
        active_profile: profile,
        inherited_env: std::env::vars().collect(),
        running_experimental_native_tabs: None,
        merge_defaults: false,
    };

    let path = match discover_config_file_from_env(config_path) {
        ConfigDiscovery::DefaultEmbedded => {
            let (synthesized, inline_profiles) = InlineRuleProfiles::split(default_config(&opts));
            return Ok(LoadedStartupConfig {
                synthesized,
                inline_profiles,
                resolved_path: None,
                content_hash: None,
            });
        }
        ConfigDiscovery::Ambiguous(candidates) => {
            let msg = ConfigDiscovery::format_ambiguous_error(&candidates);
            eprintln!("ERROR: {msg}");
            return Err(msg);
        }
        ConfigDiscovery::File(p) => std::path::absolute(&p).unwrap_or(p),
    };

    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) => {
            let msg = format!("failed to read config '{}': {err}", path.display());
            eprintln!("ERROR: {msg}");
            return Err(msg);
        }
    };
    opts.merge_defaults = should_merge_defaults_for_disk_path(Some(&path));
    let res = parse_config_str(&raw, &opts);
    if !res.allow_reload_config() {
        let mut lines = Vec::with_capacity(res.errors.len());
        for e in &res.errors {
            let formatted = e.format_upstream();
            eprintln!("{formatted}");
            lines.push(formatted);
        }
        let msg = if lines.is_empty() {
            format!("invalid configuration in '{}'", path.display())
        } else {
            format!(
                "invalid configuration in '{}':\n{}",
                path.display(),
                lines.join("\n")
            )
        };
        return Err(msg);
    }
    for e in &res.errors {
        eprintln!("WARN: config error (non-fatal): {}", e.format_upstream());
    }
    for w in &res.warnings {
        eprintln!("WARN: {}", w.format_upstream());
    }
    let content_hash = *blake3::hash(raw.as_bytes()).as_bytes();
    let (synthesized, inline_profiles) = InlineRuleProfiles::split(res);
    Ok(LoadedStartupConfig {
        synthesized,
        inline_profiles,
        resolved_path: Some(path),
        content_hash: Some(content_hash),
    })
}

#[cfg(any(unix, windows))]
fn resolve_socket_and_wal(flags: &DaemonCliFlags) -> Result<(PathBuf, PathBuf), String> {
    #[cfg(unix)]
    let socket_path = {
        use aero_ipc::unix_sec::resolve_default_socket_path;

        match &flags.socket_path {
            Some(p) => p.clone(),
            None => match resolve_default_socket_path() {
                Ok(p) => p,
                Err(err) => {
                    let msg = format!("cannot resolve IPC socket path: {err}");
                    eprintln!("ERROR: {msg}");
                    return Err(msg);
                }
            },
        }
    };

    #[cfg(windows)]
    let socket_path = {
        const DEFAULT_WINDOWS_PIPE: &str = r"\\.\pipe\aerogrid";

        let raw_path = if let Some(p) = &flags.socket_path {
            p.clone()
        } else if let Ok(env_sock) = std::env::var("AEROGRID_SOCKET")
            && !env_sock.is_empty()
        {
            PathBuf::from(env_sock)
        } else {
            PathBuf::from(DEFAULT_WINDOWS_PIPE)
        };

        let Some(pipe_str) = raw_path.to_str() else {
            let msg = "Windows Named Pipe path must be valid UTF-8".to_owned();
            eprintln!("ERROR: {msg}");
            return Err(msg);
        };
        if let Err(err) = aero_ipc::validate_windows_pipe_path(pipe_str) {
            eprintln!("ERROR: {err}");
            return Err(err);
        }
        raw_path
    };

    if flags.wal_path.is_none()
        && let Err(err) = aero_daemon::wal::check_legacy_recovery()
    {
        let msg = format!(
            "cannot start AeroGrid. Finish recovery with the previous version first ({err})."
        );
        eprintln!("ERROR: {msg}");
        return Err(msg);
    }
    let wal_path = match &flags.wal_path {
        Some(p) => p.clone(),
        None => match resolve_default_wal_path() {
            Ok(p) => p,
            Err(err) => {
                let msg = format!("cannot resolve WAL path: {err}");
                eprintln!("ERROR: {msg}");
                return Err(msg);
            }
        },
    };
    Ok((socket_path, wal_path))
}

#[cfg(unix)]
fn wait_for_termination_signal(
    mut daemon_shutdown: tokio::sync::watch::Receiver<bool>,
) -> impl Future<Output = ()> {
    use tokio::signal::unix::{SignalKind, signal};

    let register = |kind| {
        signal(kind)
            .inspect_err(|err| eprintln!("WARN: cannot register {kind:?}: {err}"))
            .ok()
    };
    let mut sigterm = register(SignalKind::terminate());
    let mut sigint = register(SignalKind::interrupt());

    async move {
        tokio::select! {
            () = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            () = async {
                if let Some(ref mut s) = sigint {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            () = async {
                while !*daemon_shutdown.borrow() {
                    if daemon_shutdown.changed().await.is_err() {
                        break;
                    }
                }
            } => {}
        }
    }
}

#[cfg(windows)]
async fn wait_for_termination_signal(mut daemon_shutdown: tokio::sync::watch::Receiver<bool>) {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = async {
            while !*daemon_shutdown.borrow() {
                if daemon_shutdown.changed().await.is_err() {
                    break;
                }
            }
        } => {}
    }
}

#[cfg(target_os = "linux")]
struct WatchdogChild {
    stdin: Option<std::process::ChildStdin>,
    child: std::process::Child,
}

#[cfg(target_os = "linux")]
impl WatchdogChild {
    fn spawn(
        socket_path: &std::path::Path,
        wal_path: &std::path::Path,
        display: Option<&str>,
    ) -> Option<Self> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("WARN: Layer-2 watchdog disabled (cannot resolve current_exe: {err})");
                return None;
            }
        };
        let mut cmd = Command::new(exe);
        cmd.arg("--watchdog")
            .arg("--parent-pid")
            .arg(std::process::id().to_string())
            .arg("--socket")
            .arg(socket_path)
            .arg("--wal-path")
            .arg(wal_path);
        if let Some(d) = display {
            cmd.arg("--display").arg(d);
        }
        // Separate process group (`setpgid(0, 0)`) makes watchdog immune to `killall aerogrid-daemon`!
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                eprintln!("WARN: Layer-2 watchdog failed to spawn: {err}");
                return None;
            }
        };
        let stdin = child.stdin.take();
        Some(Self { stdin, child })
    }

    fn signal_clean_exit(mut self) {
        use std::io::Write;
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"C");
            let _ = stdin.flush();
        }
        let _ = self.child.wait();
    }
}

#[cfg(target_os = "linux")]
enum SinkState {
    Buffering(Vec<aero_platform::PlatformEvent>),
    Attached(aero_daemon::DaemonHandle),
}

/// Race-free FIFO startup event sink bridging `aero-x11-worker` and `DaemonHandle` (`H5`).
///
/// Guards both buffering state and handle under a single `Mutex` so no startup event is ever
/// dropped or reordered during `attach`, and forwards post-attach causal events via
/// `send_platform_event_from_os_thread` (`blocking_send` for causal events).
#[cfg(target_os = "linux")]
struct DeferredX11EventSink {
    state: std::sync::Mutex<SinkState>,
}

#[cfg(target_os = "linux")]
impl DeferredX11EventSink {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: std::sync::Mutex::new(SinkState::Buffering(Vec::new())),
        })
    }

    fn push(&self, ev: aero_platform::PlatformEvent) {
        let attached_handle = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            match &mut *guard {
                SinkState::Buffering(buf) => {
                    buf.push(ev);
                    return;
                }
                SinkState::Attached(handle) => handle.clone(),
            }
        };
        let is_shutdown = matches!(ev, aero_platform::PlatformEvent::ShutdownRequested);
        attached_handle.send_platform_event_from_os_thread(ev);
        if is_shutdown {
            attached_handle.request_shutdown();
        }
    }

    async fn attach(&self, handle: aero_daemon::DaemonHandle) {
        loop {
            let batch = {
                let Ok(mut guard) = self.state.lock() else {
                    return;
                };
                match &mut *guard {
                    SinkState::Buffering(buf) if buf.is_empty() => {
                        *guard = SinkState::Attached(handle);
                        return;
                    }
                    SinkState::Buffering(buf) => std::mem::take(buf),
                    SinkState::Attached(_) => return,
                }
            };
            for ev in batch {
                let is_shutdown = matches!(ev, aero_platform::PlatformEvent::ShutdownRequested);
                handle.send_platform_event(ev).await;
                if is_shutdown {
                    handle.request_shutdown();
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn build_x11_startup_config(
    flags: &DaemonCliFlags,
    synthesized: &aero_config::SynthesizedConfig,
    clock_origin: std::time::Instant,
) -> aero_backend_linux_x11::X11Config {
    let initial_keymap = synthesized
        .keymaps
        .iter()
        .find(|k| k.mode == "main")
        .cloned()
        .unwrap_or_else(|| aero_platform::CompiledKeymap {
            mode: "main".to_owned(),
            bindings: Vec::new(),
        });
    aero_backend_linux_x11::X11Config {
        display: flags.display.clone(),
        replace: flags.replace,
        force_replace_de: flags.force,
        use_physical_preset: synthesized.linux.use_physical_preset,
        read_only: flags.read_only,
        initial_keymap,
        clock_origin: Some(clock_origin),
    }
}

/// Binds `IpcServer` with a bounded retry when `s.lock` is held temporarily by:
/// - our own Layer-2 `--watchdog` finishing crash recovery (`s.sock` unreachable, 3 s timeout), or
/// - an outgoing `aerogrid-daemon` instance shutting down after `SelectionClear` during `--replace`
///   (`allow_replace_wait == true`, 5 s timeout, retrying even while `s.sock` is closing, `v0.4.0 C5`).
#[cfg(unix)]
async fn bind_ipc_server_with_watchdog_retry(
    ipc_cfg: aero_ipc::server::IpcServerConfig,
    hub: std::sync::Arc<aero_ipc::subscribe::SubscriberHub>,
    allow_replace_wait: bool,
) -> std::io::Result<aero_ipc::server::IpcServer> {
    use std::io::ErrorKind;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use aero_ipc::server::IpcServer;

    let timeout = if allow_replace_wait {
        Duration::from_secs(5)
    } else {
        Duration::from_secs(3)
    };
    let deadline = Instant::now() + timeout;
    loop {
        match IpcServer::bind(ipc_cfg.clone(), std::sync::Arc::clone(&hub)) {
            Ok(server) => return Ok(server),
            Err(err) if err.kind() == ErrorKind::AddrInUse => {
                // Without `--replace`, fail fast if `s.sock` accepts connections (another live
                // daemon owns the session). Under `--replace`, wait up to 5 s for Instance A to
                // finish clean shutdown & drop `s.lock` after `SelectionClear` (`C5`).
                let live_daemon =
                    !allow_replace_wait && UnixStream::connect(&ipc_cfg.socket_path).is_ok();
                if live_daemon || Instant::now() >= deadline {
                    return Err(err);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Installs the `TDD.md §10.2` Layer-3 aborting panic hook so a panic on an OS worker or the
/// Brain actor immediately exits and closes the watchdog pipe instead of freezing the desktop (`C5`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn install_aborting_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        std::process::abort();
    }));
}

/// Layer-4 startup WAL sweep (strictly AFTER acquiring `s.lock`!): verify boot ID before restoring
/// any stranded windows from an unrecovered prior crash, then remove the consumed WAL (`C2`).
#[cfg(target_os = "linux")]
fn run_startup_wal_sweep(wal_path: &std::path::Path, display: Option<&str>) -> bool {
    if let Ok(Some(stale_wal)) = read_and_verify_wal(wal_path) {
        let live_boot = current_os_boot_id();
        if stale_wal.payload.os_boot_id == live_boot
            || stale_wal.payload.os_boot_id == "os-boot-unknown"
        {
            let summary = aero_backend_linux_x11::recover_x11_windows_from_wal(
                display,
                &stale_wal.payload.entries,
            );
            if summary.all_restored() {
                let _ = remove_wal_if_present(wal_path);
            }
        } else {
            let _ = remove_wal_if_present(wal_path);
        }
    }
    x11_journal_cleared(wal_path)
}

#[cfg(target_os = "linux")]
fn x11_journal_cleared(path: &std::path::Path) -> bool {
    if matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return true;
    }
    eprintln!(
        "ERROR: unresolved X11 recovery journal; retry --recover-only on the original display"
    );
    false
}

/// Reconciles any leftover WAL entries through the claimed connection before adoption, after
/// same-socket `--replace` acquires `s.lock` (`v0.4.0 H4`), bypassing `SubstructureRedirect`.
#[cfg(target_os = "linux")]
async fn reconcile_leftover_wal_on_live_x11(
    wal_path: &std::path::Path,
    backend: &std::sync::Arc<aero_backend_linux_x11::backend::X11Claim>,
) {
    if let Ok(Some(stale_wal)) = read_and_verify_wal(wal_path) {
        let live_boot = current_os_boot_id();
        if stale_wal.payload.os_boot_id == live_boot
            || stale_wal.payload.os_boot_id == "os-boot-unknown"
        {
            let entries = stale_wal.payload.entries;
            let backend_clone = std::sync::Arc::clone(backend);
            let (tx, rx) = tokio::sync::oneshot::channel();
            // A wedged server must not block Tokio runtime teardown on a
            // spawn_blocking join. Failure aborts startup with the WAL intact.
            let worker = std::thread::Builder::new()
                .name("x11-reconcile".into())
                .spawn(move || {
                    let summary = backend_clone.recover(&entries);
                    drop(backend_clone);
                    let _ = tx.send(summary);
                });
            if worker.is_ok()
                && matches!(tokio::time::timeout(std::time::Duration::from_millis(1500),rx).await, Ok(Ok(summary)) if summary.all_restored())
            {
                let _ = remove_wal_if_present(wal_path);
            }
        } else {
            let _ = remove_wal_if_present(wal_path);
        }
    }
}

/// Never unwind the socket guard while a detached worker could still publish.
/// Returning normally would also wait indefinitely in Tokio runtime teardown.
#[cfg(target_os = "linux")]
async fn wayland_shutdown_step<T>(step: impl Future<Output = T>) -> T {
    if let Ok(value) = tokio::time::timeout(std::time::Duration::from_secs(2), step).await {
        value
    } else {
        eprintln!("ERROR: Wayland shutdown stalled; terminating under the session lock");
        std::process::exit(2);
    }
}

#[cfg(target_os = "linux")]
fn wayland_signals() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

#[cfg(target_os = "linux")]
async fn run_until_shutdown(
    shutdown: impl Future<Output = ()>,
    attach: impl Future<Output = ()>,
    startup: impl Future<Output = ()>,
) {
    // A constantly refilled FIFO need never finish attaching. A latched
    // tray Quit must win even when startup could complete in one poll.
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        () = &mut shutdown => return,
        () = attach => {}
    }
    // Recheck after draining: Quit may have arrived during the final batch.
    tokio::select! {
        biased;
        () = &mut shutdown => {}
        () = startup => shutdown.await,
    }
}

#[cfg(target_os = "linux")]
fn wayland_event_sink(
    sink: std::sync::Arc<aero_daemon::FifoPlatformEventSink>,
    quit: std::sync::Arc<tokio::sync::Notify>,
) -> aero_backend_linux_wayland::gnome::WaylandEventSink {
    use aero_platform::{PlatformEvent, TrayAction};
    std::sync::Arc::new(move |ev| {
        if matches!(
            ev,
            PlatformEvent::TrayAction {
                action: TrayAction::Quit,
                ..
            }
        ) {
            // One sticky permit even before attachment, independent of FIFO eviction.
            quit.notify_one();
        } else {
            sink.push(ev);
        }
    })
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
async fn run_wayland_daemon_async(
    flags: DaemonCliFlags,
    kind: aero_backend_linux_wayland::WaylandBackendKind,
    session: &mut WaylandSession,
) -> u8 {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use aero_backend_linux_wayland::WaylandBackendKind;
    use aero_backend_linux_wayland::gnome::{GnomeBackend, GnomeBackendConfig};
    use aero_backend_linux_wayland::kde::{KdeBackend, KdeBackendConfig};
    use aero_config::TargetProfile;
    use aero_daemon::{
        BrainConfig, DaemonHandle, DiskWalWriter, PlanCoordinator, PlanCoordinatorConfig,
    };
    use aero_ipc::server::IpcServerConfig;
    use aero_ipc::subscribe::SubscriberHub;
    use aero_platform::{CoordSpace, MonitorInfo, PlatformBackend, Rect};

    let profile = match kind {
        WaylandBackendKind::Gnome => TargetProfile::LinuxGnome,
        WaylandBackendKind::Kde => TargetProfile::LinuxKde,
    };
    let Ok(LoadedStartupConfig {
        synthesized,
        resolved_path: resolved_config_path,
        content_hash: initial_config_hash,
        ..
    }) = load_startup_config(flags.config_path.as_deref(), profile)
    else {
        return 2;
    };
    let Ok((socket_path, wal_path)) = resolve_socket_and_wal(&flags) else {
        return 2;
    };

    let hub = SubscriberHub::new();
    let mut ipc_cfg = IpcServerConfig::new(socket_path.clone(), env!("CARGO_PKG_VERSION"));
    ipc_cfg.require_session_token = synthesized.ipc.require_session_token;
    ipc_cfg.compat_tmp_socket = flags.compat_tmp_socket;
    ipc_cfg.read_only = flags.read_only;

    if let Err(msg) = aero_ipc::validate_compat_tmp_socket_allowed(
        ipc_cfg.compat_tmp_socket,
        ipc_cfg.require_session_token,
    ) {
        eprintln!("ERROR: {msg}");
        return 2;
    }

    let termination = match wayland_signals() {
        Ok(signals) => signals,
        Err(err) => {
            eprintln!("ERROR: cannot register Wayland termination signals: {err}");
            return 2;
        }
    };
    tokio::pin!(termination);
    // Acquire `s.lock` via `IpcServer::bind` STRICTLY BEFORE binding `aerogrid-gnome.sock` or
    // claiming `org.aerogrid.KWinBridge` (`R2-C2`).
    session.unserved =
        match bind_ipc_server_with_watchdog_retry(ipc_cfg, Arc::clone(&hub), false).await {
            Ok(s) => Some(s),
            Err(err) => {
                eprintln!("ERROR: failed to bind IPC server: {err}");
                return 2;
            }
        };

    // Wayland uses compositor-side 3s auto-restore + `systemd` `RestartSec=5s` (NO X11 `--watchdog`, `R2-C5`).
    install_aborting_panic_hook();

    let connection = tokio::select! {
        biased;
        () = &mut termination => return 0,
        result = zbus::Connection::session() => result,
    };
    let dbus_conn = match connection {
        Ok(c) => c,
        Err(err) => {
            eprintln!("ERROR: cannot connect to Session D-Bus for Wayland backend: {err}");
            return 2;
        }
    };

    let clock_origin = Instant::now();
    let initial_keymap = synthesized
        .keymaps
        .iter()
        .find(|k| k.mode == "main")
        .cloned()
        .unwrap_or_else(|| aero_platform::CompiledKeymap {
            mode: "main".to_owned(),
            bindings: Vec::new(),
        });
    // Use Tokio-safe `FifoPlatformEventSink` (NEVER `DeferredX11EventSink::blocking_send` from
    // Tokio worker threads, which panics & `SIGABRT`s on the first causal event, `R2-C1`)!
    let deferred_sink = aero_daemon::FifoPlatformEventSink::new();
    let quit = Arc::new(tokio::sync::Notify::new());
    let event_sink = wayland_event_sink(Arc::clone(&deferred_sink), Arc::clone(&quit));

    let loaded = aero_daemon::LoadedProbe::from_env(profile);
    let kwin_trace = (matches!(kind, WaylandBackendKind::Kde)
        && std::env::var_os("AEROGRID_LOADED_TIMINGS").is_none()
        && std::env::var_os("AEROGRID_KWIN_WAL_TIMINGS").is_some_and(|v| v == "1"))
    .then(|| Arc::new(aero_backend_linux_wayland::kde::KwinWalTrace::default()));
    let mut backend: Arc<dyn PlatformBackend> = match kind {
        WaylandBackendKind::Gnome => {
            let Some(state_dir) = socket_path.parent().map(Path::to_path_buf) else {
                eprintln!("ERROR: IPC socket path has no parent directory");
                return 2;
            };
            let mut g_cfg = GnomeBackendConfig::new(state_dir, initial_keymap);
            g_cfg.use_physical_preset = synthesized.linux.use_physical_preset;
            g_cfg.read_only = flags.read_only;
            g_cfg.clock_origin = Some(clock_origin);
            match GnomeBackend::start(g_cfg, dbus_conn.clone(), event_sink) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("ERROR: failed starting GNOME Wayland backend: {err}");
                    return 2;
                }
            }
        }
        WaylandBackendKind::Kde => {
            let mut k_cfg = KdeBackendConfig::new(initial_keymap);
            k_cfg.wal_trace = kwin_trace.clone();
            k_cfg.use_physical_preset = synthesized.linux.use_physical_preset;
            k_cfg.kde_modal_overlay = synthesized.linux.kde.modal_overlay;
            k_cfg.read_only = flags.read_only;
            k_cfg.clock_origin = Some(clock_origin);
            let started = match loaded
                .as_ref()
                .and_then(aero_daemon::LoadedProbe::kwin_witness)
            {
                Some(witness) => {
                    KdeBackend::start_observed(k_cfg, dbus_conn.clone(), event_sink, witness).await
                }
                None => KdeBackend::start(k_cfg, dbus_conn.clone(), event_sink).await,
            };
            match started {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("ERROR: failed starting KDE Plasma 6 Wayland backend: {err}");
                    // The exported KWin interface holds a connection clone.
                    // Close it before the session guard releases s.lock.
                    let _ = wayland_shutdown_step(dbus_conn.close()).await;
                    return 2;
                }
            }
        }
    };

    // Bootstrap with a placeholder logical monitor until the compositor bridge sends `Hello` /
    // `PollCommands` (`PlatformEvent::BridgeReconnected` immediately replaces it).
    let bootstrap_monitors = vec![MonitorInfo {
        id: "wayland-bootstrap-0".to_owned(),
        name: "Wayland Display".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 0, 1920, 1080),
        coord_space: CoordSpace::Logical,
        scale_factor: 1.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    }];

    let gnome_timings = loaded.is_none()
        && matches!(kind, WaylandBackendKind::Gnome)
        && std::env::var_os("AEROGRID_GNOME_WAL_TIMINGS").is_some_and(|v| v == "1");
    let writer = DiskWalWriter::new(wal_path);
    #[cfg(all(target_os = "linux", debug_assertions))]
    let writer = if gnome_timings
        && std::env::var_os("AEROGRID_GNOME_OPEN_SCHED").is_some_and(|v| v == "1")
    {
        writer.with_gnome_open_scheduler()
    } else {
        writer
    };
    let wal = Arc::new(writer);
    let mut coordinator = PlanCoordinator::new(
        Arc::clone(&backend),
        wal.clone(),
        PlanCoordinatorConfig::default(),
    );
    let export = loaded.map(|probe| probe.attach(&mut coordinator));
    if gnome_timings {
        coordinator = coordinator.with_gnome_wal_timings();
    }
    if let Some(trace) = kwin_trace {
        coordinator = coordinator.with_kwin_wal_timings(trace);
    }
    let coordinator = Arc::new(coordinator);
    let handle = DaemonHandle::spawn_with_clock_origin_and_options(
        BrainConfig {
            profile,
            config: synthesized,
            explicit_config_path: flags.config_path.clone(),
            config_path: resolved_config_path,
            initial_config_hash,
            monitors: bootstrap_monitors,
            read_only: flags.read_only,
            server_version_and_hash: env!("CARGO_PKG_VERSION").to_owned(),
            sync_plan_execution: false,
        },
        Arc::clone(&backend),
        Arc::clone(&coordinator),
        hub,
        clock_origin,
        true,
    );
    let handle_for_shutdown = handle.clone();
    let (server_shutdown_tx, server_shutdown_rx) = tokio::sync::watch::channel(false);
    let mut daemon_shutdown = handle.subscribe_shutdown();
    let shutdown = async {
        tokio::select! {
            () = quit.notified() => {}
            () = &mut termination => {}
            _ = daemon_shutdown.wait_for(|shutdown| *shutdown) => {}
        }
        handle.request_shutdown();
    };
    let mut ipc_task = None;
    let attach = deferred_sink.attach(
        handle.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(move || handle_for_shutdown.request_shutdown()),
    );
    let startup = async {
        if let Some(server) = session.unserved.take() {
            let handle_for_ipc = Arc::new(handle.clone());
            ipc_task = Some(tokio::spawn(async move {
                server
                    .serve_returning_guard(handle_for_ipc, server_shutdown_rx)
                    .await
            }));
        }
        handle.trigger_after_startup().await;
    };
    run_until_shutdown(shutdown, attach, startup).await;
    let _ = server_shutdown_tx.send(true);
    session.served = match ipc_task {
        Some(task) => {
            let Ok(Ok(guard)) = wayland_shutdown_step(task).await else {
                eprintln!("ERROR: lost Wayland IPC guard before restoration");
                std::process::exit(2);
            };
            Some(guard)
        }
        None if session.unserved.is_some() => None,
        _ => unreachable!("IPC ownership must be unique"),
    };

    wayland_shutdown_step(async {
        handle.stop_actor_without_restore().await;
        wal.begin_close();
        coordinator.wait_in_flight_idle().await;
    })
    .await;
    let (summary, kde_entries) = if flags.read_only {
        (None, None)
    } else {
        let recovery_entries = coordinator.current_recovery_entries();
        let restoring = Arc::clone(&backend);
        wayland_shutdown_step(tokio::task::spawn_blocking(move || {
            let summary = restoring
                .restore_all_windows_blocking(&recovery_entries, Duration::from_millis(1500));
            (
                Some(summary),
                (kind == WaylandBackendKind::Kde).then_some(recovery_entries),
            )
        }))
        .await
        .unwrap_or_default()
    };
    // Stage drain does not join a timed-out or superseded blocking WAL write.
    let finalized = wayland_shutdown_step(tokio::task::spawn_blocking(move || {
        wal.finish_wayland(summary, kde_entries.as_deref())
    }))
    .await;

    drop(handle);
    drop(coordinator);
    drop(deferred_sink);
    wayland_shutdown_step(async move {
        // The dispatcher can still own the backend while discarding queued
        // work. Its final drop must not unlink a successor's bridge socket.
        while Arc::get_mut(&mut backend).is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let _ = tokio::task::spawn_blocking(move || drop(backend)).await;
        if kind == WaylandBackendKind::Kde {
            // The exported KWin interface retains its own connection clone.
            let _ = dbus_conn
                .release_name(aero_backend_linux_wayland::kde::KWIN_BRIDGE_BUS_NAME)
                .await;
        }
        let _ = dbus_conn.close().await;
    })
    .await;
    if let Some(export) = export {
        export(matches!(finalized, Ok(Ok(true))));
    }
    if matches!(finalized, Ok(Ok(_))) {
        0
    } else {
        eprintln!("ERROR: Wayland WAL finalization failed: {finalized:?}");
        2
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
async fn run_x11_daemon_async(flags: DaemonCliFlags) -> u8 {
    use std::sync::Arc;
    use std::time::Instant;

    use aero_backend_linux_x11::X11Backend;
    use aero_config::TargetProfile;
    use aero_daemon::{
        BrainConfig, DaemonHandle, DiskWalWriter, PlanCoordinator, PlanCoordinatorConfig,
    };
    use aero_ipc::server::IpcServerConfig;
    use aero_ipc::subscribe::SubscriberHub;
    use aero_platform::{PlatformEvent, SimInstant};

    let profile = TargetProfile::LinuxX11;
    let Ok(LoadedStartupConfig {
        synthesized,
        resolved_path: resolved_config_path,
        content_hash: initial_config_hash,
        ..
    }) = load_startup_config(flags.config_path.as_deref(), profile)
    else {
        return 2;
    };
    let Ok((socket_path, wal_path)) = resolve_socket_and_wal(&flags) else {
        return 2;
    };

    let hub = SubscriberHub::new();
    let mut ipc_cfg = IpcServerConfig::new(socket_path.clone(), env!("CARGO_PKG_VERSION"));
    ipc_cfg.require_session_token = synthesized.ipc.require_session_token;
    ipc_cfg.compat_tmp_socket = flags.compat_tmp_socket;
    ipc_cfg.read_only = flags.read_only;

    if let Err(msg) = aero_ipc::validate_compat_tmp_socket_allowed(
        ipc_cfg.compat_tmp_socket,
        ipc_cfg.require_session_token,
    ) {
        eprintln!("ERROR: {msg}");
        return 2;
    }

    let clock_origin = Instant::now();
    let x11_cfg = build_x11_startup_config(&flags, &synthesized, clock_origin);
    let deferred_sink = DeferredX11EventSink::new();
    let sink_for_worker = Arc::clone(&deferred_sink);

    let (server, watchdog, x11_start) = if flags.replace {
        // Bind-first `--replace` (`v0.4.0 H4`):
        // - If `IpcServer::bind` succeeds immediately, no live `aerogrid-daemon` holds `s.lock` (e.g.,
        //   replacing i3/openbox or post-crash recovery), so run the WAL sweep strictly BEFORE
        //   selecting `SubstructureRedirect`.
        // - If `AddrInUse`, another `aerogrid-daemon` holds `s.lock`; acquire `WM_S{screen}` FIRST so
        //   Instance A yields on `SelectionClear`, wait up to 5 s for `s.lock`, then reconcile any
        //   leftover WAL through our live WM connection (bypassing `SubstructureRedirect`).
        // - Any other bind error (`PermissionDenied`, symlink `O_NOFOLLOW`, etc.) fails fast BEFORE
        //   evicting the existing WM!
        match aero_ipc::server::IpcServer::bind(ipc_cfg.clone(), Arc::clone(&hub)) {
            Ok(server) => {
                if !run_startup_wal_sweep(&wal_path, flags.display.as_deref()) {
                    return 2;
                }
                let watchdog = if flags.no_watchdog {
                    None
                } else {
                    WatchdogChild::spawn(&socket_path, &wal_path, flags.display.as_deref())
                };
                install_aborting_panic_hook();
                let started = match X11Backend::connect_and_start(
                    x11_cfg,
                    Arc::new(move |ev| sink_for_worker.push(ev)),
                ) {
                    Ok(started) => started,
                    Err(err) => {
                        eprintln!("ERROR: failed to start Linux X11 backend: {err}");
                        if let Some(wd) = watchdog {
                            wd.signal_clean_exit();
                        }
                        return 2;
                    }
                };
                (server, watchdog, started)
            }
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                let claim = match X11Backend::claim(&x11_cfg) {
                    Ok(claim) => Arc::new(claim),
                    Err(err) => {
                        eprintln!("ERROR: failed to start Linux X11 backend: {err}");
                        return 2;
                    }
                };
                let server = match bind_ipc_server_with_watchdog_retry(
                    ipc_cfg,
                    Arc::clone(&hub),
                    true,
                )
                .await
                {
                    Ok(s) => s,
                    Err(err) => {
                        eprintln!(
                            "ERROR: failed to bind IPC server after --replace takeover: {err}"
                        );
                        return 2;
                    }
                };
                reconcile_leftover_wal_on_live_x11(&wal_path, &claim).await;
                if !x11_journal_cleared(&wal_path) {
                    return 2;
                }
                let Some(claim) = Arc::into_inner(claim) else {
                    return 2;
                };
                let started = match X11Backend::start_claimed(
                    claim,
                    x11_cfg,
                    Arc::new(move |ev| sink_for_worker.push(ev)),
                ) {
                    Ok(started) => started,
                    Err(err) => {
                        eprintln!("ERROR: failed to adopt X11 windows: {err}");
                        return 2;
                    }
                };
                let watchdog = if flags.no_watchdog {
                    None
                } else {
                    WatchdogChild::spawn(&socket_path, &wal_path, flags.display.as_deref())
                };
                install_aborting_panic_hook();
                (server, watchdog, started)
            }
            Err(err) => {
                eprintln!("ERROR: failed to bind IPC server: {err}");
                return 2;
            }
        }
    } else {
        // Normal startup: acquire exclusive `flock(s.lock)` FIRST so a duplicate daemon NEVER runs
        // startup WAL recovery or touches windows belonging to a live daemon (`C2`, `C5`)!
        let server =
            match bind_ipc_server_with_watchdog_retry(ipc_cfg, Arc::clone(&hub), false).await {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("ERROR: failed to bind IPC server: {err}");
                    return 2;
                }
            };
        if !run_startup_wal_sweep(&wal_path, flags.display.as_deref()) {
            return 2;
        }

        let watchdog = if flags.no_watchdog {
            None
        } else {
            WatchdogChild::spawn(&socket_path, &wal_path, flags.display.as_deref())
        };
        install_aborting_panic_hook();

        let started = match X11Backend::connect_and_start(
            x11_cfg,
            Arc::new(move |ev| sink_for_worker.push(ev)),
        ) {
            Ok(started) => started,
            Err(err) => {
                eprintln!("ERROR: failed to start Linux X11 backend: {err}");
                if let Some(wd) = watchdog {
                    wd.signal_clean_exit();
                }
                return 2;
            }
        };
        (server, watchdog, started)
    };

    let backend = x11_start.backend;
    let writer = DiskWalWriter::new(wal_path.clone());
    #[cfg(debug_assertions)]
    let writer = if std::env::var_os("AEROGRID_X11_WAL_SCHED").is_some_and(|v| v == "1")
        && std::env::var_os("AEROGRID_LOADED_TIMINGS").is_none()
        && std::env::var_os("AEROGRID_MEASURE_LOADED").is_none()
    {
        writer.with_x11_scheduler()
    } else {
        writer
    };
    let wal = Arc::new(writer);
    let mut coordinator = PlanCoordinator::new(
        backend.clone(),
        wal.clone(),
        PlanCoordinatorConfig::default(),
    );
    let export = aero_daemon::configure_loaded_probe(&mut coordinator, profile);
    if export.is_none() && std::env::var_os("AEROGRID_X11_WAL_TIMINGS").is_some_and(|v| v == "1") {
        coordinator = coordinator.with_wal_timings();
    }
    let coordinator = Arc::new(coordinator);
    // `defer_shutdown_restore = true`: `serve_x11_until_shutdown` runs the single authoritative
    // clean-shutdown restore pass strictly AFTER stopping Brain and draining `PlanCoordinator` (`H3`).
    let handle = DaemonHandle::spawn_with_clock_origin_and_options(
        BrainConfig {
            profile,
            config: synthesized,
            explicit_config_path: flags.config_path.clone(),
            config_path: resolved_config_path,
            initial_config_hash,
            monitors: x11_start.monitors,
            read_only: flags.read_only,
            server_version_and_hash: env!("CARGO_PKG_VERSION").to_owned(),
            sync_plan_execution: false,
        },
        backend.clone(),
        Arc::clone(&coordinator),
        hub,
        clock_origin,
        true,
    );

    if let Some(point) = x11_start.initial_pointer {
        handle
            .send_platform_event(PlatformEvent::PointerMoved {
                point,
                hit: aero_platform::PointerHit::Unknown,
                at: SimInstant(0),
            })
            .await;
    }
    for (adopted, lifetime) in x11_start.adopted_windows {
        handle
            .send_platform_event(PlatformEvent::X11WindowCreated {
                lifetime,
                info: Box::new(adopted),
                at: SimInstant(0),
            })
            .await;
    }
    deferred_sink.attach(handle.clone()).await;

    let restored = serve_x11_until_shutdown(
        server,
        handle,
        coordinator,
        backend,
        watchdog,
        wal,
        clock_origin,
    )
    .await;
    if let Some(export) = export {
        export(restored);
    }
    0
}

#[cfg(target_os = "linux")]
async fn serve_x11_until_shutdown(
    server: aero_ipc::server::IpcServer,
    handle: aero_daemon::DaemonHandle,
    coordinator: std::sync::Arc<aero_daemon::PlanCoordinator>,
    backend: std::sync::Arc<aero_backend_linux_x11::X11Backend>,
    watchdog: Option<WatchdogChild>,
    wal: std::sync::Arc<aero_daemon::DiskWalWriter>,
    clock_origin: std::time::Instant,
) -> bool {
    use aero_backend_linux_wayland::lock_watcher::{LockStateEmitter, watch_x11_session};
    use std::sync::Arc;
    use std::time::Duration;

    let (server_shutdown_tx, server_shutdown_rx) = tokio::sync::watch::channel(false);
    // IPC can answer on another worker as soon as it is spawned. Register
    // synchronously so an immediate SIGTERM still follows the WAL drain path.
    let termination = wait_for_termination_signal(handle.subscribe_shutdown());
    // The X11 worker's blocking sink is unsafe on Tokio. Use an independent
    // causal FIFO for bus transitions, with the same clock as X11 and Brain.
    let sink = aero_daemon::FifoPlatformEventSink::new();
    sink.attach(
        handle.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(|| {}),
    )
    .await;
    let watcher = tokio::spawn(watch_x11_session(LockStateEmitter::new(
        Arc::new(move |event| sink.push(event)),
        Arc::new(move || {
            aero_platform::SimInstant(
                u64::try_from(clock_origin.elapsed().as_micros()).unwrap_or(u64::MAX),
            )
        }),
        None,
    )));
    let handle_for_ipc = Arc::new(handle.clone());
    let ipc_task = tokio::spawn(async move {
        server
            .serve_returning_guard(handle_for_ipc, server_shutdown_rx)
            .await
    });
    // Trigger `after-startup-command` strictly AFTER adoption + IPC accept loop start (`H1`, `M4`).
    handle.trigger_after_startup().await;

    termination.await;
    watcher.abort();
    let _ = watcher.await;
    // C4/H3 Step 1: stop IPC accept loop while retaining `socket_guard` (`s.lock`).
    let _ = server_shutdown_tx.send(true);
    let socket_guard = ipc_task.await.ok().and_then(Result::ok);

    // C4/H3 Step 2–3: stop Brain without inline restore & drain all in-flight `PlanCoordinator` work.
    handle.stop_actor_without_restore().await;
    coordinator.wait_in_flight_idle().await;
    let mut recovery_entries = coordinator.current_recovery_entries();
    let wal_path = wal.path().to_owned();
    // C4/H3 Step 4: run single authoritative blocking restore + X11 worker join on `spawn_blocking`.
    let backend_for_shutdown = Arc::clone(&backend);
    let summary = tokio::task::spawn_blocking(move || {
        let durable = wal
            .finish()
            .ok()
            .and_then(|()| read_and_verify_wal(wal.path()).ok());
        let verified = durable.is_some();
        if let Some(doc) = durable.flatten() {
            for entry in doc.payload.entries {
                if !recovery_entries.contains(&entry) {
                    recovery_entries.push(entry);
                }
            }
        }
        let mut summary = backend_for_shutdown
            .shutdown_and_join_with_entries(&recovery_entries, Duration::from_millis(1500));
        if !verified {
            summary.failed += 1;
        }
        summary
    })
    .await
    .unwrap_or(aero_platform::RestoreSummary {
        restored: 0,
        failed: 1,
    });

    // C4/H3 Step 5: on complete restore, remove WAL & signal clean exit BEFORE dropping `s.lock`;
    // on partial/failed restore, drop `s.lock` FIRST so the watchdog can acquire `s.lock` on EOF!
    let clean = x11_clean_shutdown(summary, &wal_path);
    if clean {
        if let Some(wd) = watchdog {
            let _ = tokio::task::spawn_blocking(move || wd.signal_clean_exit()).await;
        }
        drop(socket_guard);
    } else {
        drop(socket_guard);
        drop(watchdog);
    }
    clean
}

#[cfg(target_os = "linux")]
fn x11_clean_shutdown(summary: aero_platform::RestoreSummary, path: &std::path::Path) -> bool {
    if !summary.all_restored() {
        return false;
    }
    if let Err(err) = remove_wal_if_present(path) {
        eprintln!("ERROR: X11 WAL cleanup failed: {err}");
        return false;
    }
    true
}

#[cfg(any(unix, windows))]
async fn run_mock_daemon_async(flags: DaemonCliFlags) -> u8 {
    use std::sync::Arc;

    use aero_daemon::{
        BrainConfig, DaemonHandle, DiskWalWriter, HeadlessMockBackend, PlanCoordinator,
        PlanCoordinatorConfig,
    };
    #[cfg(unix)]
    use aero_ipc::server::IpcServerConfig;
    use aero_ipc::subscribe::SubscriberHub;
    #[cfg(windows)]
    use aero_ipc::win_server::{IpcServer as WinIpcServer, IpcServerConfig};
    use aero_platform::{CoordSpace, MonitorInfo, Rect};

    let profile = default_host_profile();
    let Ok(LoadedStartupConfig {
        synthesized,
        inline_profiles,
        resolved_path: resolved_config_path,
        content_hash: initial_config_hash,
    }) = load_startup_config(flags.config_path.as_deref(), profile)
    else {
        return 2;
    };
    let Ok((socket_path, wal_path)) = resolve_socket_and_wal(&flags) else {
        return 2;
    };

    let hub = SubscriberHub::new();
    let mut ipc_cfg = IpcServerConfig::new(socket_path, env!("CARGO_PKG_VERSION"));
    ipc_cfg.require_session_token = synthesized.ipc.require_session_token;
    ipc_cfg.compat_tmp_socket = flags.compat_tmp_socket;
    ipc_cfg.read_only = flags.read_only;

    #[cfg(unix)]
    let server = match bind_ipc_server_with_watchdog_retry(ipc_cfg, Arc::clone(&hub), false).await {
        Ok(s) => s,
        Err(err) => {
            eprintln!("ERROR: failed to bind IPC server: {err}");
            return 2;
        }
    };
    #[cfg(windows)]
    let server = match WinIpcServer::bind(ipc_cfg, Arc::clone(&hub)) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("ERROR: failed to bind Windows Named Pipe IPC server: {err}");
            return 2;
        }
    };

    let backend = Arc::new(HeadlessMockBackend::new(profile.default_capabilities()));
    let wal = Arc::new(DiskWalWriter::new(wal_path));
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));

    let brain_cfg = BrainConfig {
        profile,
        config: synthesized,
        explicit_config_path: flags.config_path,
        config_path: resolved_config_path,
        initial_config_hash,
        monitors: vec![MonitorInfo {
            id: "mock-display-1".to_owned(),
            name: "Mock Primary Display".to_owned(),
            is_primary: true,
            rect: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1080),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            appkit_screen_index: None,
            tiling_height_inset: 0,
        }],
        read_only: flags.read_only,
        server_version_and_hash: env!("CARGO_PKG_VERSION").to_owned(),
        sync_plan_execution: false,
    };

    let handle = DaemonHandle::spawn_with_inline_profiles(
        brain_cfg,
        backend.clone(),
        coordinator,
        hub,
        std::time::Instant::now(),
        false,
        inline_profiles,
    );
    backend.attach_handle(handle.clone());

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let daemon_shutdown_rx = handle.subscribe_shutdown();
    let handle_for_startup = handle.clone();
    let ipc_task = tokio::spawn(async move { server.serve(Arc::new(handle), shutdown_rx).await });
    handle_for_startup.trigger_after_startup().await;

    wait_for_termination_signal(daemon_shutdown_rx).await;
    let _ = shutdown_tx.send(true);
    let _ = ipc_task.await;
    0
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct MonotonicClock(std::time::Instant);

#[cfg(target_os = "macos")]
impl aero_platform::Clock for MonotonicClock {
    fn now(&self) -> aero_platform::SimInstant {
        let us = u64::try_from(self.0.elapsed().as_micros()).unwrap_or(u64::MAX);
        aero_platform::SimInstant(us)
    }
}

#[cfg(target_os = "macos")]
struct MacOsWatchdogChild {
    stdin: Option<std::process::ChildStdin>,
    child: std::process::Child,
}

#[cfg(target_os = "macos")]
impl MacOsWatchdogChild {
    fn spawn(socket_path: &Path, wal_path: &Path) -> Option<Self> {
        let raw_exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("WARN: Layer-2 watchdog disabled (cannot resolve current_exe: {err})");
                return None;
            }
        };
        // Canonicalize symlinked installs (e.g. Homebrew `/opt/homebrew/bin/aerogrid-daemon`, `L2`).
        let exe = std::fs::canonicalize(&raw_exe).unwrap_or(raw_exe);
        let parent_dir = exe.parent()?;
        let watchdog_bin = parent_dir.join("aerogrid-watchdog");
        if !watchdog_bin.is_file() {
            eprintln!(
                "WARN: Layer-2 watchdog disabled (sibling binary '{}' not found)",
                watchdog_bin.display()
            );
            return None;
        }
        let mut child = match aero_backend_macos::native::spawn_macos_watchdog_child(
            &watchdog_bin,
            socket_path,
            wal_path,
            std::process::id(),
        ) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("WARN: Layer-2 watchdog failed to spawn: {err}");
                return None;
            }
        };
        let stdin = child.stdin.take();
        Some(Self { stdin, child })
    }

    fn signal_clean_exit(mut self) {
        use std::io::Write;
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"C");
            let _ = stdin.flush();
        }
        let _ = self.child.wait();
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_boot_error(payload: &aero_daemon::WalPayload, live: &str) -> Option<RecoveryStatusReport> {
    if payload.entries.is_empty()
        || [payload.os_boot_id.as_str(), live]
            .iter()
            .all(|s| !s.is_empty() && *s != "os-boot-unknown")
    {
        return None;
    }
    Some(RecoveryStatusReport::error(
        Some(payload.wal_seq),
        0,
        0,
        0,
        payload.entries.len(),
        "boot identity unavailable; retaining recovery.json",
    ))
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct MacOsWalSweepError {
    message: String,
    can_archive: bool,
    wal_blake3: Option<[u8; 32]>,
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn is_wal_error_archivable(err: &aero_daemon::WalError) -> bool {
    match err {
        aero_daemon::WalError::Json(_)
        | aero_daemon::WalError::ChecksumMismatch
        | aero_daemon::WalError::UnsupportedSchema(_) => true,
        aero_daemon::WalError::Io(io_err) => io_err.kind() == std::io::ErrorKind::InvalidData,
    }
}

#[cfg(any(target_os = "macos", test))]
fn is_accessibility_recovery_error(msg: &str) -> bool {
    msg.contains("kTCCServiceAccessibility") || msg.contains("Accessibility required")
}

#[cfg(any(target_os = "macos", test))]
fn run_macos_startup_wal_sweep_classified(
    path: &Path,
    boot: &str,
    recover: impl FnOnce(&Path, &aero_daemon::WalPayload) -> RecoveryStatusReport,
) -> Result<(), MacOsWalSweepError> {
    let Some(doc) = read_and_verify_wal(path).map_err(|e| {
        let can_archive = is_wal_error_archivable(&e);
        let wal_blake3 = if can_archive {
            aero_daemon::wal::hash_wal_file_if_present(path)
                .ok()
                .flatten()
        } else {
            None
        };
        MacOsWalSweepError {
            can_archive,
            wal_blake3,
            message: format!("cannot verify {}: {e}", path.display()),
        }
    })?
    else {
        return Ok(());
    };
    let payload = doc.payload;
    if macos_boot_error(&payload, boot).is_some() {
        return Err(MacOsWalSweepError {
            message: format!("boot identity unavailable; preserving {}", path.display()),
            can_archive: true,
            wal_blake3: aero_daemon::wal::hash_wal_file_if_present(path)
                .ok()
                .flatten(),
        });
    }
    if payload.entries.is_empty() || payload.os_boot_id != boot {
        return remove_wal_if_present(path).map_err(|e| MacOsWalSweepError {
            message: e.to_string(),
            can_archive: false,
            wal_blake3: None,
        });
    }
    let report = recover(path, &payload);
    if !report.ok || report.failed != 0 {
        let can_archive = !is_accessibility_recovery_error(&report.message);
        let wal_blake3 = if can_archive {
            aero_daemon::wal::hash_wal_file_if_present(path)
                .ok()
                .flatten()
        } else {
            None
        };
        return Err(MacOsWalSweepError {
            message: format!(
                "startup recovery incomplete: {}; preserving {}",
                report.message,
                path.display()
            ),
            can_archive,
            wal_blake3,
        });
    }
    Ok(())
}

#[cfg(test)]
fn run_macos_startup_wal_sweep(
    path: &Path,
    boot: &str,
    recover: impl FnOnce(&Path, &aero_daemon::WalPayload) -> RecoveryStatusReport,
) -> Result<(), String> {
    run_macos_startup_wal_sweep_classified(path, boot, recover).map_err(|e| e.message)
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone)]
enum MacOsStartupFailure {
    AlreadyRunning,
    RecoveryBlocked {
        message: String,
        can_archive: bool,
        wal_blake3: Option<[u8; 32]>,
    },
    Fatal(String),
}

#[cfg(target_os = "macos")]
fn record_macos_startup_error(msg: &str) -> Option<PathBuf> {
    aero_ipc::unix_sec::append_private_startup_log(msg).ok()
}

#[cfg(target_os = "macos")]
fn format_macos_alert_body(msg: &str, log_path: Option<&Path>) -> String {
    match log_path {
        Some(path) => format!("{msg}\n\nStartup log: {}", path.display()),
        None => msg.to_owned(),
    }
}

#[cfg(target_os = "macos")]
fn archive_macos_wal_under_lock(
    socket_path: &Path,
    wal_path: &Path,
    expected_blake3: Option<[u8; 32]>,
) -> Result<Option<PathBuf>, String> {
    use std::os::unix::net::UnixStream;

    use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};

    if UnixStream::connect(socket_path).is_ok() {
        return Err("another AeroGrid daemon is currently running".to_owned());
    }
    let _lock_guard = match try_acquire_socket_lock(socket_path) {
        Ok(SocketLockAttempt::Acquired(guard)) => guard,
        Ok(SocketLockAttempt::DirectoryMissing) => {
            return Err(
                "session lock directory is missing; refusing unlocked WAL archive".to_owned(),
            );
        }
        Ok(SocketLockAttempt::HeldByAnotherProcess) => {
            return Err(
                "another AeroGrid daemon or recovery process holds the session lock".to_owned(),
            );
        }
        Err(err) => return Err(format!("failed to acquire session lock: {err}")),
    };
    if UnixStream::connect(socket_path).is_ok() {
        return Err(
            "another AeroGrid daemon became active while acquiring session lock".to_owned(),
        );
    }
    aero_daemon::wal::archive_wal_file(wal_path, expected_blake3)
        .map_err(|err| format!("failed to archive '{}': {err}", wal_path.display()))
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_lines, clippy::needless_pass_by_value)]
fn run_macos_daemon(flags: DaemonCliFlags) -> u8 {
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use aero_backend_macos::native::{
        MacOsRuntimeStart, MacOsShutdownHooks, MacOsStartupAlertKind,
        confirm_macos_recovery_archive, is_bundled_macos_app, request_startup_access,
        run_macos_main_loop, show_macos_startup_alert,
    };
    use aero_classify::macos::MacosHiddenAppPolicy;
    use aero_config::TargetProfile;
    use aero_daemon::{
        BrainConfig, DaemonHandle, DiskWalWriter, FifoPlatformEventSink, PlanCoordinator,
        PlanCoordinatorConfig,
    };
    use aero_ipc::server::IpcServerConfig;
    use aero_ipc::subscribe::SubscriberHub;

    let interactive_app = !flags.no_ax_prompt && is_bundled_macos_app();

    let profile = TargetProfile::MacOs;
    let LoadedStartupConfig {
        synthesized,
        inline_profiles,
        resolved_path: resolved_config_path,
        content_hash: initial_config_hash,
    } = match load_startup_config(flags.config_path.as_deref(), profile) {
        Ok(loaded) => loaded,
        Err(msg) => {
            let log_path = record_macos_startup_error(&msg);
            if interactive_app {
                show_macos_startup_alert(
                    MacOsStartupAlertKind::Critical,
                    "AeroGrid failed to start",
                    &format_macos_alert_body(&msg, log_path.as_deref()),
                );
            }
            return 2;
        }
    };
    let (socket_path, wal_path) = match resolve_socket_and_wal(&flags) {
        Ok(pair) => pair,
        Err(msg) => {
            let log_path = record_macos_startup_error(&msg);
            if interactive_app {
                show_macos_startup_alert(
                    MacOsStartupAlertKind::Critical,
                    "AeroGrid failed to start",
                    &format_macos_alert_body(&msg, log_path.as_deref()),
                );
            }
            return 2;
        }
    };

    if !request_startup_access(!flags.no_ax_prompt) {
        let msg = "macOS Accessibility permission (kTCCServiceAccessibility) is required. \
             Grant Accessibility access to AeroGrid in System Settings -> Privacy & Security -> Accessibility \
             (or pass --mock-backend for headless testing).";
        eprintln!("ERROR: {msg}");
        let _ = record_macos_startup_error(msg);
        return 2;
    }

    for attempt in 0u8..2 {
        if attempt > 0 && !request_startup_access(false) {
            let msg = "macOS Accessibility permission (kTCCServiceAccessibility) was revoked before retry.";
            eprintln!("ERROR: {msg}");
            let log_path = record_macos_startup_error(msg);
            if interactive_app {
                show_macos_startup_alert(
                    MacOsStartupAlertKind::Critical,
                    "AeroGrid failed to start",
                    &format_macos_alert_body(msg, log_path.as_deref()),
                );
            }
            return 2;
        }
        let clock_origin = Instant::now();
        let clock: Arc<dyn aero_platform::Clock> = Arc::new(MonotonicClock(clock_origin));
        let deferred_sink = FifoPlatformEventSink::new();
        let sink_for_engine = Arc::clone(&deferred_sink);
        let failure_slot: Arc<Mutex<Option<MacOsStartupFailure>>> = Arc::new(Mutex::new(None));
        let failure_slot_for_ready = Arc::clone(&failure_slot);

        let start = MacOsRuntimeStart {
            self_pid: std::process::id(),
            experimental_native_tabs: synthesized.experimental_native_tabs,
            hidden_app_policy: MacosHiddenAppPolicy::from_config_flag(
                !flags.read_only && synthesized.automatically_unhide_macos_hidden_apps,
            ),
            clock,
            event_sink: Arc::new(move |ev| sink_for_engine.push(ev)),
        };

        let synthesized_attempt = synthesized.clone();
        let inline_profiles_attempt = inline_profiles.clone();
        let explicit_config_path = flags.config_path.clone();
        let resolved_config_path_attempt = resolved_config_path.clone();
        let socket_path_attempt = socket_path.clone();
        let wal_path_attempt = wal_path.clone();
        let read_only = flags.read_only;
        let compat_tmp_socket = flags.compat_tmp_socket;
        let no_watchdog = flags.no_watchdog;

        let res = run_macos_main_loop(start, move |live| {
            let set_failure = |failure: MacOsStartupFailure| {
                if let Ok(mut slot) = failure_slot_for_ready.lock() {
                    *slot = Some(failure);
                }
            };

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|err| {
                    let msg = format!("failed to initialize Tokio runtime: {err}");
                    set_failure(MacOsStartupFailure::Fatal(msg.clone()));
                    msg
                })?;

            let hub = SubscriberHub::new();
            let mut ipc_cfg =
                IpcServerConfig::new(socket_path_attempt.clone(), env!("CARGO_PKG_VERSION"));
            ipc_cfg.require_session_token = synthesized_attempt.ipc.require_session_token;
            ipc_cfg.compat_tmp_socket = compat_tmp_socket;
            ipc_cfg.read_only = read_only;

            // Acquire exclusive `flock(s.lock)` FIRST before startup WAL sweep (`C2`, `C5`).
            let server = rt
                .block_on(bind_ipc_server_with_watchdog_retry(
                    ipc_cfg,
                    Arc::clone(&hub),
                    false,
                ))
                .map_err(|err| {
                    if err.kind() == std::io::ErrorKind::AddrInUse
                        && UnixStream::connect(&socket_path_attempt).is_ok()
                    {
                        set_failure(MacOsStartupFailure::AlreadyRunning);
                        "another AeroGrid instance is already running".to_owned()
                    } else {
                        let msg = format!("failed to bind IPC server: {err}");
                        set_failure(MacOsStartupFailure::Fatal(msg.clone()));
                        msg
                    }
                })?;
            let coordinator_config = PlanCoordinatorConfig::default();
            if coordinator_config.os_boot_id == "os-boot-unknown" {
                let msg = "cannot establish macOS boot identity for crash recovery".to_owned();
                set_failure(MacOsStartupFailure::Fatal(msg.clone()));
                return Err(msg);
            }
            if let Err(sweep_err) = run_macos_startup_wal_sweep_classified(
                &wal_path_attempt,
                &coordinator_config.os_boot_id,
                execute_macos_wal_recovery,
            ) {
                set_failure(MacOsStartupFailure::RecoveryBlocked {
                    message: sweep_err.message.clone(),
                    can_archive: sweep_err.can_archive,
                    wal_blake3: sweep_err.wal_blake3,
                });
                return Err(sweep_err.message);
            }

            let watchdog = if no_watchdog {
                None
            } else {
                MacOsWatchdogChild::spawn(&socket_path_attempt, &wal_path_attempt)
            };
            install_aborting_panic_hook();

            let initial_keymap = synthesized_attempt
                .keymaps
                .iter()
                .find(|k| k.mode == "main")
                .cloned()
                .unwrap_or_else(|| aero_platform::CompiledKeymap {
                    mode: "main".to_owned(),
                    bindings: Vec::new(),
                });

            let wal = Arc::new(DiskWalWriter::new(wal_path_attempt.clone()));
            let coordinator = Arc::new(PlanCoordinator::new(
                live.engine.clone(),
                wal,
                coordinator_config,
            ));
            let rt_handle = rt.handle().clone();
            // Delegate clean-shutdown restoration strictly to `C4` Steps 4–5 (zero double-restore, `H9`).
            let handle = {
                let _enter = rt.enter();
                DaemonHandle::spawn_with_inline_profiles(
                    BrainConfig {
                        profile,
                        config: synthesized_attempt,
                        explicit_config_path,
                        config_path: resolved_config_path_attempt,
                        initial_config_hash,
                        monitors: live.initial_monitors,
                        read_only,
                        server_version_and_hash: env!("CARGO_PKG_VERSION").to_owned(),
                        sync_plan_execution: false,
                    },
                    live.engine.clone(),
                    Arc::clone(&coordinator),
                    hub,
                    clock_origin,
                    true,
                    inline_profiles_attempt,
                )
            };

            rt.block_on(deferred_sink.attach(
                handle.clone(),
                rt_handle.clone(),
                Arc::clone(&live.request_shutdown),
            ));

            // Register initial `main`-mode Carbon hotkeys asynchronously on Main Queue (`TDD.md §7.3.4`).
            live.engine
                .install_initial_keymap(&initial_keymap, |warnings| {
                    for w in warnings {
                        eprintln!("WARN: {w}");
                    }
                });

            let (server_shutdown_tx, server_shutdown_rx) = tokio::sync::watch::channel(false);
            let mut daemon_shutdown_rx = handle.subscribe_shutdown();
            let handle_for_ipc = Arc::new(handle.clone());
            let handle_for_startup = handle.clone();
            let ipc_task_slot: Arc<Mutex<Option<tokio::task::JoinHandle<_>>>> =
                Arc::new(Mutex::new(None));
            let ipc_task_slot_for_start = Arc::clone(&ipc_task_slot);
            let rt_handle_for_start = rt_handle.clone();
            let req_shutdown = Arc::clone(&live.request_shutdown);

            // Started strictly AFTER `hooks_slot` is populated, GCD signals are armed, and initial
            // regular apps are queued onto Per-PID workers (`H1`).
            let start_serving = Box::new(move || {
                let task = rt_handle_for_start.spawn(async move {
                    server
                        .serve_returning_guard(handle_for_ipc, server_shutdown_rx)
                        .await
                });
                if let Ok(mut slot) = ipc_task_slot_for_start.lock() {
                    *slot = Some(task);
                }
                let _shutdown_bridge = rt_handle_for_start.spawn(async move {
                    while !*daemon_shutdown_rx.borrow() {
                        if daemon_shutdown_rx.changed().await.is_err() {
                            break;
                        }
                    }
                    req_shutdown();
                });
                let _startup_task = rt_handle_for_start.spawn(async move {
                    handle_for_startup.trigger_after_startup().await;
                });
            });

            let held_socket_guard = Arc::new(Mutex::new(None));
            let held_socket_guard_for_quiesce = Arc::clone(&held_socket_guard);
            let rt_handle_for_quiesce = rt_handle;

            let shutdown_path = wal_path_attempt.clone();
            let quiesce_daemon = Box::new(move || {
                let _ = server_shutdown_tx.send(true);
                let maybe_task = ipc_task_slot.lock().ok().and_then(|mut s| s.take());
                let sock_guard = maybe_task
                    .and_then(|t| rt_handle_for_quiesce.block_on(t).ok())
                    .and_then(Result::ok);
                if let Ok(mut slot) = held_socket_guard_for_quiesce.lock() {
                    *slot = sock_guard;
                }
                // C4 Step 2–3: stop Brain without restore, mark coordinator shutting down & await idle (`H1`).
                rt_handle_for_quiesce.block_on(handle.stop_actor_without_restore());
                rt_handle_for_quiesce.block_on(coordinator.wait_in_flight_idle());
                Box::new(move || shutdown_entries(&coordinator, &shutdown_path))
                    as aero_backend_macos::native::app::ShutdownSnapshot
            });

            let finalize_after_restore =
                Box::new(move |outcome: aero_backend_macos::MacOsRecoveryOutcome| {
                    if outcome.all_restored() && remove_wal_if_present(&wal_path_attempt).is_ok() {
                        if let Some(wd) = watchdog {
                            wd.signal_clean_exit();
                        }
                    } else {
                        // Drop watchdog pipe WITHOUT `b'C'` sentinel so watchdog preserves/retakes recovery (`C4`).
                        drop(watchdog);
                    }
                    if let Ok(mut slot) = held_socket_guard.lock() {
                        *slot = None;
                    }
                    rt.shutdown_timeout(Duration::from_millis(500));
                });

            Ok(MacOsShutdownHooks {
                start_serving,
                quiesce_daemon,
                finalize_after_restore,
            })
        });

        match res {
            Ok(()) => return 0,
            Err(err) => {
                let failure = failure_slot
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .unwrap_or_else(|| MacOsStartupFailure::Fatal(err.clone()));
                eprintln!("ERROR: {err}");
                let log_path = record_macos_startup_error(&err);
                match failure {
                    MacOsStartupFailure::AlreadyRunning => {
                        if interactive_app {
                            show_macos_startup_alert(
                                MacOsStartupAlertKind::Info,
                                "AeroGrid is already running",
                                "Another AeroGrid instance is already active. Look for the AeroGrid icon in your menu bar.",
                            );
                        }
                        return 2;
                    }
                    MacOsStartupFailure::RecoveryBlocked {
                        message,
                        can_archive: true,
                        wal_blake3,
                    } if interactive_app && attempt == 0 => {
                        let prompt = format!(
                            "{message}\n\n\
                             Click \"Archive & Start\" to move the recovery file aside and launch AeroGrid, \
                             or \"Quit\" to leave it intact and inspect hidden windows first."
                        );
                        if confirm_macos_recovery_archive(
                            "AeroGrid could not finish window recovery",
                            &format_macos_alert_body(&prompt, log_path.as_deref()),
                        ) {
                            match archive_macos_wal_under_lock(&socket_path, &wal_path, wal_blake3)
                            {
                                Ok(_) => continue,
                                Err(arch_err) => {
                                    eprintln!("ERROR: {arch_err}");
                                    let arch_log = record_macos_startup_error(&arch_err);
                                    show_macos_startup_alert(
                                        MacOsStartupAlertKind::Critical,
                                        "AeroGrid failed to start",
                                        &format_macos_alert_body(&arch_err, arch_log.as_deref()),
                                    );
                                    return 2;
                                }
                            }
                        }
                        return 2;
                    }
                    MacOsStartupFailure::RecoveryBlocked { message, .. }
                    | MacOsStartupFailure::Fatal(message) => {
                        if interactive_app {
                            show_macos_startup_alert(
                                MacOsStartupAlertKind::Critical,
                                "AeroGrid failed to start",
                                &format_macos_alert_body(&message, log_path.as_deref()),
                            );
                        }
                        return 2;
                    }
                }
            }
        }
    }
    2
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum WindowsStartupWalAction {
    Absent,
    RemoveEmpty {
        wal_seq: u64,
    },
    DiscardStaleBoot {
        wal_seq: u64,
        wal_boot_id: String,
        live_boot_id: String,
        entries: usize,
    },
    Restore {
        payload: aero_daemon::WalPayload,
    },
    Invalid {
        message: String,
        can_archive: bool,
        wal_blake3: Option<[u8; 32]>,
    },
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum WindowsWalSweepOutcome {
    Clean,
    RemovedEmpty {
        wal_seq: u64,
    },
    DiscardedStaleBoot {
        wal_seq: u64,
        wal_boot_id: String,
        live_boot_id: String,
        entries: usize,
    },
    RestoredAndRemoved {
        wal_seq: u64,
        restored: usize,
    },
    RestoreIncompletePreserved {
        wal_seq: u64,
        restored: usize,
        failed: usize,
        reason: String,
    },
    ArchivedInvalid {
        archive_path: Option<PathBuf>,
        reason: String,
    },
    InvalidPreserved {
        reason: String,
    },
}

#[cfg(any(target_os = "windows", test))]
fn classify_windows_startup_wal(
    read_result: Result<Option<aero_daemon::WalDocument>, aero_daemon::WalError>,
    live_boot_id: &str,
    wal_blake3: Option<[u8; 32]>,
) -> WindowsStartupWalAction {
    let doc = match read_result {
        Ok(None) => return WindowsStartupWalAction::Absent,
        Ok(Some(doc)) => doc,
        Err(err) => {
            let can_archive = is_wal_error_archivable(&err);
            return WindowsStartupWalAction::Invalid {
                message: err.to_string(),
                can_archive,
                wal_blake3: if can_archive { wal_blake3 } else { None },
            };
        }
    };
    let payload = doc.payload;
    if payload.entries.is_empty() {
        return WindowsStartupWalAction::RemoveEmpty {
            wal_seq: payload.wal_seq,
        };
    }
    let wal_boot = payload.os_boot_id.as_str();
    let both_boots_known = !wal_boot.is_empty()
        && wal_boot != "os-boot-unknown"
        && !live_boot_id.is_empty()
        && live_boot_id != "os-boot-unknown";
    if both_boots_known && wal_boot != live_boot_id {
        return WindowsStartupWalAction::DiscardStaleBoot {
            wal_seq: payload.wal_seq,
            wal_boot_id: payload.os_boot_id,
            live_boot_id: live_boot_id.to_owned(),
            entries: payload.entries.len(),
        };
    }
    WindowsStartupWalAction::Restore { payload }
}

#[cfg(any(target_os = "windows", test))]
fn run_windows_startup_wal_sweep_with(
    wal_path: &Path,
    live_boot_id: &str,
    restore: impl FnOnce(&[aero_platform::RecoveryEntry]) -> aero_platform::RestoreSummary,
) -> WindowsWalSweepOutcome {
    let (read_result, raw_blake3) = aero_daemon::wal::read_and_verify_wal_with_hash(wal_path);
    let wal_blake3 = match &read_result {
        Err(err) if is_wal_error_archivable(err) => raw_blake3,
        _ => None,
    };
    match classify_windows_startup_wal(read_result, live_boot_id, wal_blake3) {
        WindowsStartupWalAction::Absent => WindowsWalSweepOutcome::Clean,
        WindowsStartupWalAction::RemoveEmpty { wal_seq } => match remove_wal_if_present(wal_path) {
            Ok(()) => WindowsWalSweepOutcome::RemovedEmpty { wal_seq },
            Err(err) => WindowsWalSweepOutcome::InvalidPreserved {
                reason: format!("failed to remove empty WAL '{}': {err}", wal_path.display()),
            },
        },
        WindowsStartupWalAction::DiscardStaleBoot {
            wal_seq,
            wal_boot_id,
            live_boot_id,
            entries,
        } => match remove_wal_if_present(wal_path) {
            Ok(()) => WindowsWalSweepOutcome::DiscardedStaleBoot {
                wal_seq,
                wal_boot_id,
                live_boot_id,
                entries,
            },
            Err(err) => WindowsWalSweepOutcome::InvalidPreserved {
                reason: format!("failed to remove stale WAL '{}': {err}", wal_path.display()),
            },
        },
        WindowsStartupWalAction::Restore { payload } => {
            let summary = restore(&payload.entries);
            if summary.all_restored() {
                match remove_wal_if_present(wal_path) {
                    Ok(()) => WindowsWalSweepOutcome::RestoredAndRemoved {
                        wal_seq: payload.wal_seq,
                        restored: summary.restored,
                    },
                    Err(err) => WindowsWalSweepOutcome::RestoreIncompletePreserved {
                        wal_seq: payload.wal_seq,
                        restored: summary.restored,
                        failed: summary.failed,
                        reason: format!(
                            "restored {} windows but failed to remove '{}': {err}",
                            summary.restored,
                            wal_path.display()
                        ),
                    },
                }
            } else {
                WindowsWalSweepOutcome::RestoreIncompletePreserved {
                    wal_seq: payload.wal_seq,
                    restored: summary.restored,
                    failed: summary.failed,
                    reason: format!(
                        "startup recovery incomplete; preserving '{}'",
                        wal_path.display()
                    ),
                }
            }
        }
        WindowsStartupWalAction::Invalid {
            message,
            can_archive,
            wal_blake3,
        } => {
            if can_archive {
                match aero_daemon::wal::archive_wal_file(wal_path, wal_blake3) {
                    Ok(archive_path) => WindowsWalSweepOutcome::ArchivedInvalid {
                        archive_path,
                        reason: message,
                    },
                    Err(err) => WindowsWalSweepOutcome::InvalidPreserved {
                        reason: format!("{message}; archive failed: {err}"),
                    },
                }
            } else {
                WindowsWalSweepOutcome::InvalidPreserved { reason: message }
            }
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_lines)]
async fn run_windows_daemon_async(flags: DaemonCliFlags) -> u8 {
    use std::sync::Arc;
    use std::time::Duration;

    use aero_backend_windows::{
        ModeKeymap, WindowsBackend,
        win32_util::{
            SingleInstanceMutex, SingleInstanceOutcome, ensure_per_monitor_v2_dpi,
            enumerate_monitors, restore_windows_from_wal_entries,
        },
    };
    use aero_config::TargetProfile;
    use aero_daemon::win_log::log_event;
    use aero_daemon::{
        BrainConfig, DaemonHandle, DiskWalWriter, PlanCoordinator, PlanCoordinatorConfig,
    };
    use aero_ipc::subscribe::SubscriberHub;
    use aero_ipc::win_server::{IpcServer, IpcServerConfig};
    use aero_platform::{CoordSpace, MonitorInfo, PlatformEvent, Rect};

    let _single_instance = match SingleInstanceMutex::acquire() {
        Ok(SingleInstanceOutcome::Acquired(mutex)) => mutex,
        Ok(SingleInstanceOutcome::AlreadyExists) => {
            let msg = "another aerogrid-daemon instance is already running";
            log_event("ERROR", msg);
            eprintln!("ERROR: {msg}");
            return 2;
        }
        Err(err) => {
            let msg = format!("failed to acquire single-instance mutex: {err}");
            log_event("ERROR", &msg);
            eprintln!("ERROR: {msg}");
            return 2;
        }
    };

    if let Err(err) = ensure_per_monitor_v2_dpi() {
        let msg = format!("DPI awareness setup failed: {err}");
        log_event("ERROR", &msg);
        eprintln!("ERROR: {msg}");
        return 2;
    }

    let profile = TargetProfile::Windows;
    let LoadedStartupConfig {
        synthesized,
        resolved_path: resolved_config_path,
        content_hash: initial_config_hash,
        ..
    } = match load_startup_config(flags.config_path.as_deref(), profile) {
        Ok(loaded) => loaded,
        Err(msg) => {
            log_event("ERROR", &format!("startup config load failed: {msg}"));
            return 2;
        }
    };
    match &resolved_config_path {
        Some(path) => log_event("INFO", &format!("loaded config from '{}'", path.display())),
        None => log_event("INFO", "loaded embedded default configuration"),
    }

    let (socket_path, wal_path) = match resolve_socket_and_wal(&flags) {
        Ok(paths) => paths,
        Err(msg) => {
            log_event(
                "ERROR",
                &format!("failed to resolve socket/WAL paths: {msg}"),
            );
            return 2;
        }
    };
    log_event(
        "INFO",
        &format!(
            "resolved IPC pipe='{}' WAL='{}'",
            socket_path.display(),
            wal_path.display()
        ),
    );

    // Startup WAL recovery sweep: strictly AFTER acquiring `SingleInstanceMutex` and BEFORE
    // binding IPC, starting the backend, spawning the watchdog, or starting PlanCoordinator/Brain.
    let live_boot_id = current_os_boot_id();
    match run_windows_startup_wal_sweep_with(
        &wal_path,
        &live_boot_id,
        restore_windows_from_wal_entries,
    ) {
        WindowsWalSweepOutcome::Clean => {
            log_event("INFO", "startup WAL sweep: no leftover recovery journal");
        }
        WindowsWalSweepOutcome::RemovedEmpty { wal_seq } => {
            log_event(
                "INFO",
                &format!("startup WAL sweep: removed empty journal (seq={wal_seq})"),
            );
        }
        WindowsWalSweepOutcome::DiscardedStaleBoot {
            wal_seq,
            wal_boot_id,
            live_boot_id,
            entries,
        } => {
            log_event(
                "INFO",
                &format!(
                    "startup WAL sweep: discarded stale WAL from prior boot (seq={wal_seq}, wal_boot={wal_boot_id}, live_boot={live_boot_id}, entries={entries})"
                ),
            );
        }
        WindowsWalSweepOutcome::RestoredAndRemoved { wal_seq, restored } => {
            log_event(
                "INFO",
                &format!(
                    "startup WAL sweep: restored {restored} window(s) and removed WAL (seq={wal_seq})"
                ),
            );
        }
        WindowsWalSweepOutcome::RestoreIncompletePreserved {
            wal_seq,
            restored,
            failed,
            reason,
        } => {
            let msg = format!(
                "startup WAL sweep: {reason} (seq={wal_seq}, restored={restored}, failed={failed})"
            );
            log_event("WARN", &msg);
            eprintln!("WARN: {msg}");
        }
        WindowsWalSweepOutcome::ArchivedInvalid {
            archive_path,
            reason,
        } => {
            let msg = format!(
                "startup WAL sweep: archived invalid WAL ({reason}) to {}",
                archive_path.as_deref().map_or_else(
                    || "<already absent>".to_owned(),
                    |p| p.display().to_string()
                )
            );
            log_event("WARN", &msg);
            eprintln!("WARN: {msg}");
        }
        WindowsWalSweepOutcome::InvalidPreserved { reason } => {
            let msg = format!("startup WAL sweep: preserving unreadable WAL ({reason})");
            log_event("ERROR", &msg);
            eprintln!("ERROR: {msg}");
        }
    }

    let hub = SubscriberHub::new();
    let mut ipc_cfg = IpcServerConfig::new(socket_path.clone(), env!("CARGO_PKG_VERSION"));
    ipc_cfg.require_session_token = synthesized.ipc.require_session_token;
    ipc_cfg.compat_tmp_socket = flags.compat_tmp_socket;
    ipc_cfg.read_only = flags.read_only;

    let server = match IpcServer::bind(ipc_cfg, Arc::clone(&hub)) {
        Ok(s) => {
            log_event(
                "INFO",
                &format!("IPC Named Pipe bound at '{}'", socket_path.display()),
            );
            s
        }
        Err(err) => {
            let msg = format!("failed to bind Windows Named Pipe IPC server: {err}");
            log_event("ERROR", &msg);
            eprintln!("ERROR: {msg}");
            return 2;
        }
    };

    let clock_origin = std::time::Instant::now();
    let initial_keymap = if flags.read_only {
        ModeKeymap::new()
    } else {
        synthesized
            .keymaps
            .iter()
            .find(|k| k.mode == "main")
            .map(aero_backend_windows::compile_mode_keymap)
            .unwrap_or_default()
    };
    let build_version = aero_backend_windows::query_windows_build_version();
    log_event(
        "INFO",
        &format!(
            "detected Windows version {}.{}.{}",
            build_version.major, build_version.minor, build_version.build
        ),
    );
    let (event_tx, event_rx) = std::sync::mpsc::sync_channel::<PlatformEvent>(2048);
    let backend = match WindowsBackend::start_with_clock_origin(
        event_tx,
        Arc::new(initial_keymap),
        build_version,
        false,
        clock_origin,
    ) {
        Ok(b) => Arc::new(b),
        Err(err) => {
            let msg = format!("failed to start Windows backend: {err}");
            log_event("ERROR", &msg);
            eprintln!("ERROR: {msg}");
            return 2;
        }
    };

    let mut monitors = enumerate_monitors();
    if monitors.is_empty() {
        log_event(
            "WARN",
            "enumerate_monitors returned empty; using fallback primary monitor",
        );
        monitors.push(MonitorInfo {
            id: "windows-display-1".to_owned(),
            name: "Primary Display".to_owned(),
            is_primary: true,
            rect: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1080),
            coord_space: CoordSpace::Physical,
            scale_factor: 1.0,
            appkit_screen_index: None,
            tiling_height_inset: 0,
        });
    }
    log_event(
        "INFO",
        &format!(
            "Windows backend started (monitors={}, read_only={})",
            monitors.len(),
            flags.read_only
        ),
    );

    let wal_path_for_cleanup = wal_path.clone();
    if flags.no_watchdog {
        log_event("INFO", "Windows watchdog disabled via --no-watchdog");
    } else {
        spawn_windows_watchdog(&wal_path_for_cleanup);
    }
    let wal = Arc::new(DiskWalWriter::new(wal_path));
    let coordinator = Arc::new(PlanCoordinator::new(
        backend.clone(),
        wal,
        PlanCoordinatorConfig::default(),
    ));

    let brain_cfg = BrainConfig {
        profile,
        config: synthesized,
        explicit_config_path: flags.config_path,
        config_path: resolved_config_path,
        initial_config_hash,
        monitors,
        read_only: flags.read_only,
        server_version_and_hash: env!("CARGO_PKG_VERSION").to_owned(),
        sync_plan_execution: false,
    };

    // `defer_shutdown_restore = true`: we run the single authoritative clean-shutdown restore
    // pass strictly AFTER stopping Brain and draining `PlanCoordinator`.
    let handle = DaemonHandle::spawn_with_clock_origin_and_options(
        brain_cfg,
        backend.clone(),
        Arc::clone(&coordinator),
        hub,
        clock_origin,
        true,
    );
    let daemon_shutdown_rx = handle.subscribe_shutdown();

    let handle_for_events = handle.clone();
    let rt_handle = tokio::runtime::Handle::current();
    let _event_bridge = tokio::task::spawn_blocking(move || {
        while let Ok(ev) = event_rx.recv() {
            let is_shutdown = matches!(ev, PlatformEvent::ShutdownRequested);
            rt_handle.block_on(handle_for_events.send_platform_event(ev));
            if is_shutdown {
                handle_for_events.request_shutdown();
                break;
            }
        }
    });

    // Discover pre-existing top-level windows off-Brain via Thread 2.
    aero_platform::PlatformBackend::request_full_refresh(backend.as_ref(), 1);

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handle_for_ipc = Arc::new(handle.clone());
    let ipc_task = tokio::spawn(async move { server.serve(handle_for_ipc, shutdown_rx).await });
    handle.trigger_after_startup().await;

    wait_for_termination_signal(daemon_shutdown_rx).await;
    log_event(
        "INFO",
        "shutdown requested; stopping IPC and draining plans",
    );
    let _ = shutdown_tx.send(true);
    let _ = ipc_task.await;

    handle.stop_actor_without_restore().await;
    coordinator.wait_in_flight_idle().await;
    let coordinator_for_restore = Arc::clone(&coordinator);
    let summary = tokio::task::spawn_blocking(move || {
        coordinator_for_restore.restore_all_windows_blocking(Duration::from_millis(1500))
    })
    .await
    .unwrap_or(aero_platform::RestoreSummary {
        restored: 0,
        failed: 1,
    });
    if summary.all_restored() {
        match remove_wal_if_present(&wal_path_for_cleanup) {
            Ok(()) => log_event(
                "INFO",
                &format!(
                    "clean shutdown complete (restored={}, failed={}); WAL cleared",
                    summary.restored, summary.failed
                ),
            ),
            Err(err) => log_event(
                "WARN",
                &format!(
                    "clean shutdown restored windows (restored={}, failed={}) but WAL removal failed: {err}",
                    summary.restored, summary.failed
                ),
            ),
        }
    } else {
        log_event(
            "WARN",
            &format!(
                "shutdown restore incomplete (restored={}, failed={}); preserving WAL",
                summary.restored, summary.failed
            ),
        );
    }
    0
}

#[cfg(all(target_os = "windows", feature = "ui_access"))]
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len().saturating_add(2));
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..=(backslashes * 2) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(target_os = "windows")]
fn spawn_windows_watchdog(wal_path: &Path) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            let msg = format!("Windows watchdog disabled (cannot resolve current_exe): {err}");
            aero_daemon::win_log::log_event("WARN", &msg);
            eprintln!("WARN: {msg}");
            return;
        }
    };
    let pid = std::process::id();

    #[cfg(feature = "ui_access")]
    {
        let quoted_wal = quote_windows_arg(&wal_path.to_string_lossy());
        let watchdog_args = format!("--watchdog --parent-pid {pid} --wal-path {quoted_wal}");
        if let Err(err) =
            aero_backend_windows::win32_util::launch_watchdog_shellexecute(&exe, &watchdog_args)
        {
            let msg = format!("Windows uiAccess watchdog failed to launch: {err}");
            aero_daemon::win_log::log_event("WARN", &msg);
            eprintln!("WARN: {msg}");
        } else {
            aero_daemon::win_log::log_event(
                "INFO",
                &format!("Windows uiAccess watchdog launched for parent PID {pid}"),
            );
        }
    }

    #[cfg(not(feature = "ui_access"))]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut cmd = Command::new(&exe);
        cmd.arg("--watchdog")
            .arg("--parent-pid")
            .arg(pid.to_string())
            .arg("--wal-path")
            .arg(wal_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        if let Err(err) = cmd.spawn() {
            let msg = format!("Windows watchdog failed to spawn: {err}");
            aero_daemon::win_log::log_event("WARN", &msg);
            eprintln!("WARN: {msg}");
        } else {
            aero_daemon::win_log::log_event(
                "INFO",
                &format!("Windows watchdog spawned for parent PID {pid}"),
            );
        }
    }
}

#[cfg(any(unix, windows))]
const fn default_host_profile() -> aero_config::TargetProfile {
    #[cfg(target_os = "macos")]
    {
        aero_config::TargetProfile::MacOs
    }
    #[cfg(target_os = "windows")]
    {
        aero_config::TargetProfile::Windows
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        aero_config::TargetProfile::LinuxX11
    }
}

fn main() -> StdExitCode {
    #[cfg(unix)]
    if let Some(code) = aero_daemon::agent::dispatch() {
        return code;
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--settings")) {
        return match aero_daemon::desktop::run_settings(std::env::args_os().skip(1)) {
            Ok(status) if status.success() => StdExitCode::SUCCESS,
            result => {
                eprintln!("Could not run AeroGrid Settings: {result:?}");
                StdExitCode::FAILURE
            }
        };
    }
    #[cfg(all(target_os = "windows", not(debug_assertions)))]
    aero_backend_windows::win32_util::attach_parent_console_if_present();

    let args: Vec<String> = std::env::args().skip(1).collect();
    StdExitCode::from(run_args(&args))
}

#[cfg(all(test, target_os = "linux"))]
mod runtime_lock_test;

#[cfg(test)]
mod tests {
    use super::{RequestedBackend, parse_daemon_flags, run_args};

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn wayland_tray_quit_survives_startup_overflow() {
        use aero_platform::{PlatformEvent, SimInstant, TrayAction};
        use std::sync::Arc;
        let quit = Arc::new(tokio::sync::Notify::new());
        let send =
            super::wayland_event_sink(aero_daemon::FifoPlatformEventSink::new(), Arc::clone(&quit));
        for _ in 0..2 {
            send(PlatformEvent::TrayAction {
                action: TrayAction::Quit,
                at: SimInstant(1),
            });
        }
        // More causal events than the 2048-slot bootstrap FIFO can retain.
        for epoch in 1..=4096 {
            send(PlatformEvent::FullRefreshRequested { epoch });
        }
        super::run_until_shutdown(
            quit.notified(),
            async { panic!("attached despite buffered Quit") },
            async { panic!("served IPC or submitted startup commands despite Quit") },
        )
        .await;
        tokio::select! {
            biased;
            () = quit.notified() => panic!("duplicate shutdown"),
            () = std::future::ready(()) => {}
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn wayland_quit_during_attachment_preempts_ipc_and_startup()
    -> Result<(), tokio::time::error::Elapsed> {
        for stall in [false, true] {
            let quit = tokio::sync::Notify::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                super::run_until_shutdown(
                    quit.notified(),
                    async {
                        quit.notify_one();
                        if stall {
                            std::future::pending::<()>().await;
                        }
                    },
                    async { panic!("served IPC or submitted startup commands despite Quit") },
                ),
            )
            .await?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_clean_exit_requires_restoration_and_journal_cleanup() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("recovery.json");
        let mut summary = aero_platform::RestoreSummary::default();
        std::fs::create_dir(&path)?;
        assert!(!super::x11_clean_shutdown(summary, &path));
        std::fs::remove_dir(&path)?;
        std::fs::write(&path, b"retained")?;
        summary.failed = 1;
        assert!(!super::x11_clean_shutdown(summary, &path));
        assert_eq!(std::fs::read(&path)?, b"retained");
        summary.failed = 0;
        assert!(super::x11_clean_shutdown(summary, &path));
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[test]
    fn recovery_evidence_startup_preserves_partial_unknown_and_corrupt_journals()
    -> Result<(), Box<dyn std::error::Error>> {
        use aero_daemon::{DiskWalWriter, WAL_SCHEMA_VERSION, WalDocument, WalPayload, WalWriter};
        use aero_platform::{HideMethod, PlatformWindowHandle, RecoveryEntry, Rect};
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("state/recovery.json");
        let doc = WalDocument::seal(WalPayload {
            schema_version: WAL_SCHEMA_VERSION,
            daemon_pid: 99,
            os_boot_id: "boot".into(),
            wal_seq: 1,
            updated_at_ms: 0,
            monitors: vec![],
            entries: vec![RecoveryEntry {
                handle: PlatformWindowHandle(7),
                pid: 42,
                process_start_time: 100,
                restore_rect: Rect::new(0, 0, 800, 600),
                parked_corner_pos: None,
                hide_method: HideMethod::CornerPark,
                parked_size: None,
                taskbar_removed: false,
            }],
        })?;
        DiskWalWriter::new(path.clone()).write_wal(&doc)?;
        let original = std::fs::read(&path)?;
        for boot in ["boot", "os-boot-unknown"] {
            assert!(
                super::run_macos_startup_wal_sweep(&path, boot, |_, payload| {
                    assert_eq!(boot, "boot");
                    assert_eq!(payload, &doc.payload);
                    super::RecoveryStatusReport::error(Some(1), 0, 0, 0, 1, "AX denied")
                })
                .is_err()
            );
            assert_eq!(std::fs::read(&path)?, original);
        }
        // Accessibility permission revocation must NOT offer Archive & Start (`Gate 2 H2`).
        let Err(ax_err) = super::run_macos_startup_wal_sweep_classified(&path, "boot", |_, _| {
            super::RecoveryStatusReport::error(
                Some(1),
                0,
                0,
                0,
                1,
                aero_backend_macos::ACCESSIBILITY_RECOVERY_DENIED_MSG,
            )
        }) else {
            return Err("AX denial must fail".into());
        };
        assert!(!ax_err.can_archive);
        assert!(ax_err.wal_blake3.is_none());
        std::fs::write(&path, b"{")?;
        let Err(corrupt_err) =
            super::run_macos_startup_wal_sweep_classified(&path, "boot", |_, _| {
                panic!("corrupt WAL")
            })
        else {
            return Err("corrupt WAL must fail".into());
        };
        assert!(corrupt_err.can_archive);
        assert_eq!(std::fs::read(&path)?, b"{");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = tmp.path().join("state/link-recovery.json");
            symlink(&path, &link)?;
            let Err(link_err) =
                super::run_macos_startup_wal_sweep_classified(&link, "boot", |_, _| {
                    panic!("symlink WAL")
                })
            else {
                return Err("symlink WAL must fail".into());
            };
            assert!(
                !link_err.can_archive,
                "symlink WAL must never be offered for Archive & Start"
            );
        }
        std::fs::write(&path, original)?;
        super::run_macos_startup_wal_sweep(&path, "other-boot", |_, _| panic!("stale WAL"))?;
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn windows_startup_wal_classification_decisions() -> Result<(), Box<dyn std::error::Error>> {
        use aero_daemon::{WAL_SCHEMA_VERSION, WalDocument, WalPayload};
        use aero_platform::{HideMethod, PlatformWindowHandle, RecoveryEntry, Rect};

        let sample_entry = RecoveryEntry {
            handle: PlatformWindowHandle(9),
            pid: 123,
            process_start_time: 456,
            restore_rect: Rect::new(10, 20, 800, 600),
            parked_corner_pos: None,
            hide_method: HideMethod::CornerPark,
            parked_size: None,
            taskbar_removed: false,
        };
        let make_doc = |os_boot_id: &str, entries: Vec<RecoveryEntry>| {
            WalDocument::seal(WalPayload {
                schema_version: WAL_SCHEMA_VERSION,
                daemon_pid: 99,
                os_boot_id: os_boot_id.to_owned(),
                wal_seq: 7,
                updated_at_ms: 0,
                monitors: vec![],
                entries,
            })
        };

        assert_eq!(
            super::classify_windows_startup_wal(Ok(None), "boot-1", None),
            super::WindowsStartupWalAction::Absent
        );
        assert_eq!(
            super::classify_windows_startup_wal(
                Ok(Some(make_doc("boot-1", vec![])?)),
                "boot-1",
                None
            ),
            super::WindowsStartupWalAction::RemoveEmpty { wal_seq: 7 }
        );
        assert_eq!(
            super::classify_windows_startup_wal(
                Ok(Some(make_doc("old-boot", vec![sample_entry.clone()])?)),
                "new-boot",
                None,
            ),
            super::WindowsStartupWalAction::DiscardStaleBoot {
                wal_seq: 7,
                wal_boot_id: "old-boot".to_owned(),
                live_boot_id: "new-boot".to_owned(),
                entries: 1,
            }
        );
        let unknown_doc = make_doc("os-boot-unknown", vec![sample_entry])?;
        assert_eq!(
            super::classify_windows_startup_wal(
                Ok(Some(unknown_doc.clone())),
                "os-boot-unknown",
                None
            ),
            super::WindowsStartupWalAction::Restore {
                payload: unknown_doc.payload
            }
        );
        let bad_schema_err = aero_daemon::WalError::UnsupportedSchema(99);
        assert!(matches!(
            super::classify_windows_startup_wal(Err(bad_schema_err), "boot-1", Some([1u8; 32])),
            super::WindowsStartupWalAction::Invalid {
                can_archive: true,
                wal_blake3: Some(_),
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn windows_startup_wal_sweep_preserves_evidence() -> Result<(), Box<dyn std::error::Error>> {
        use aero_daemon::{DiskWalWriter, WAL_SCHEMA_VERSION, WalDocument, WalPayload, WalWriter};
        use aero_platform::{
            HideMethod, PlatformWindowHandle, RecoveryEntry, Rect, RestoreSummary,
        };

        let sample_entry = RecoveryEntry {
            handle: PlatformWindowHandle(9),
            pid: 123,
            process_start_time: 456,
            restore_rect: Rect::new(10, 20, 800, 600),
            parked_corner_pos: None,
            hide_method: HideMethod::CornerPark,
            parked_size: None,
            taskbar_removed: false,
        };
        let make_doc = |os_boot_id: &str, entries: Vec<RecoveryEntry>| {
            WalDocument::seal(WalPayload {
                schema_version: WAL_SCHEMA_VERSION,
                daemon_pid: 99,
                os_boot_id: os_boot_id.to_owned(),
                wal_seq: 7,
                updated_at_ms: 0,
                monitors: vec![],
                entries,
            })
        };

        #[cfg(unix)]
        let tmp = {
            use std::os::unix::fs::PermissionsExt;
            tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()?
        };
        #[cfg(not(unix))]
        let tmp = tempfile::tempdir()?;
        let wal_path = tmp.path().join("recovery.json");

        assert_eq!(
            super::run_windows_startup_wal_sweep_with(&wal_path, "boot-1", |_| {
                panic!("absent WAL must not restore")
            }),
            super::WindowsWalSweepOutcome::Clean
        );

        // Stale boot WAL is removed cleanly without calling restore.
        DiskWalWriter::new(wal_path.clone())
            .write_wal(&make_doc("old-boot", vec![sample_entry.clone()])?)?;
        assert!(matches!(
            super::run_windows_startup_wal_sweep_with(&wal_path, "live-boot", |_| {
                panic!("stale boot WAL must not restore")
            }),
            super::WindowsWalSweepOutcome::DiscardedStaleBoot { wal_seq: 7, .. }
        ));
        assert!(!wal_path.exists());

        // Incomplete restore preserves WAL untouched.
        DiskWalWriter::new(wal_path.clone())
            .write_wal(&make_doc("live-boot", vec![sample_entry])?)?;
        let preserved_bytes = std::fs::read(&wal_path)?;
        assert!(matches!(
            super::run_windows_startup_wal_sweep_with(&wal_path, "live-boot", |_| {
                RestoreSummary {
                    restored: 0,
                    failed: 1,
                }
            }),
            super::WindowsWalSweepOutcome::RestoreIncompletePreserved {
                wal_seq: 7,
                restored: 0,
                failed: 1,
                ..
            }
        ));
        assert_eq!(std::fs::read(&wal_path)?, preserved_bytes);

        // Complete restore removes WAL.
        assert_eq!(
            super::run_windows_startup_wal_sweep_with(&wal_path, "live-boot", |entries| {
                assert_eq!(entries.len(), 1);
                RestoreSummary {
                    restored: 1,
                    failed: 0,
                }
            }),
            super::WindowsWalSweepOutcome::RestoredAndRemoved {
                wal_seq: 7,
                restored: 1,
            }
        );
        assert!(!wal_path.exists());

        // Corrupt WAL is archived (never silently deleted) and original bytes remain intact.
        std::fs::write(&wal_path, b"{not-json")?;
        let super::WindowsWalSweepOutcome::ArchivedInvalid { archive_path, .. } =
            super::run_windows_startup_wal_sweep_with(&wal_path, "live-boot", |_| {
                panic!("corrupt WAL must not restore")
            })
        else {
            return Err("expected ArchivedInvalid outcome".into());
        };
        assert!(!wal_path.exists());
        let archived = archive_path.ok_or("expected archive path for corrupt WAL")?;
        assert_eq!(std::fs::read(archived)?, b"{not-json");
        Ok(())
    }

    #[test]
    fn daemon_version_and_help_exit_zero_and_invalid_flags_exit_two() {
        assert_eq!(run_args(&["-h".to_owned()]), 0);
        assert_eq!(run_args(&["--help".to_owned()]), 0);
        assert_eq!(run_args(&["-v".to_owned()]), 0);
        assert_eq!(run_args(&["--version".to_owned()]), 0);
        assert_eq!(run_args(&["--bogus".to_owned()]), 2);
        assert_eq!(run_args(&["--help".to_owned(), "--bogus".to_owned()]), 2);
        assert_eq!(run_args(&["--backend".to_owned(), "invalid".to_owned()]), 2);
    }

    #[test]
    fn daemon_parses_macos_backend_no_ax_prompt_and_launchservices_psn_flag() {
        let flags = parse_daemon_flags(&[
            "--backend".to_owned(),
            "macos".to_owned(),
            "--no-ax-prompt".to_owned(),
            "-psn_0_123456".to_owned(),
        ]);
        let Ok(flags) = flags else {
            panic!("expected valid macOS daemon flags");
        };
        assert_eq!(flags.backend, RequestedBackend::MacOs);
        assert!(flags.no_ax_prompt);
    }
}
