#![forbid(unsafe_code)]

//! `aerospaced` daemon binary entrypoint (`TDD.md §5.2, §6.2, §10.2`).

use std::path::PathBuf;
use std::process::ExitCode as StdExitCode;

use aero_daemon::{read_and_verify_wal, resolve_default_wal_path};
use aero_ipc::PROTOCOL_VERSION_V2;

#[derive(Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
struct DaemonCliFlags {
    help: bool,
    version: bool,
    config_path: Option<PathBuf>,
    socket_path: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    read_only: bool,
    mock_backend: bool,
    recover_only: bool,
    compat_tmp_socket: bool,
}

fn parse_daemon_flags(args: &[String]) -> Result<DaemonCliFlags, String> {
    let mut flags = DaemonCliFlags::default();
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
            "--read-only" => flags.read_only = true,
            "--mock-backend" => flags.mock_backend = true,
            "--recover-only" => flags.recover_only = true,
            "--compat-tmp-socket" => flags.compat_tmp_socket = true,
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
            eprintln!("ERROR: {err}");
            return 2;
        }
    };
    if flags.help {
        println!(
            "aerospaced {} (IPC v{PROTOCOL_VERSION_V2})\n\
             USAGE: aerospaced [--config-path <path>] [--socket <path>] [--wal-path <path>] \
             [--read-only] [--mock-backend] [--recover-only] [--compat-tmp-socket]",
            env!("CARGO_PKG_VERSION")
        );
        return 0;
    }
    if flags.version {
        println!("aerospaced {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if flags.recover_only {
        return run_recover_only(flags.wal_path);
    }
    if !flags.mock_backend {
        eprintln!(
            "ERROR: native OS backend not yet enabled in v0.1.0 (use --mock-backend for headless IPC mode)"
        );
        return 2;
    }

    #[cfg(unix)]
    {
        run_mock_daemon_unix(flags)
    }
    #[cfg(not(unix))]
    {
        let _ = flags;
        eprintln!("ERROR: non-Unix IPC transport lands in v0.6.0 (Windows Named Pipe backend)");
        2
    }
}

fn run_recover_only(wal_override: Option<PathBuf>) -> u8 {
    let wal_path = match wal_override.map_or_else(resolve_default_wal_path, Ok) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("ERROR: cannot resolve WAL path: {err}");
            return 2;
        }
    };
    match read_and_verify_wal(&wal_path) {
        Ok(None) => {
            println!("No recovery journal found at {}", wal_path.display());
            0
        }
        Ok(Some(doc)) => {
            println!(
                "Verified WAL seq={} with {} tracked entries at {}",
                doc.payload.wal_seq,
                doc.payload.entries.len(),
                wal_path.display()
            );
            0
        }
        Err(err) => {
            eprintln!("ERROR: WAL verification failed: {err}");
            2
        }
    }
}

#[cfg(unix)]
fn run_mock_daemon_unix(flags: DaemonCliFlags) -> u8 {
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
    rt.block_on(async move { run_mock_daemon_async(flags).await })
}

#[cfg(unix)]
fn load_startup_config(
    config_path: Option<&std::path::Path>,
    profile: aero_config::TargetProfile,
) -> Result<aero_config::SynthesizedConfig, u8> {
    use aero_config::{ParseOptions, parse_config_str};

    let Some(path) = config_path else {
        return Ok(aero_config::SynthesizedConfig::default());
    };
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) => {
            eprintln!("ERROR: failed to read config '{}': {err}", path.display());
            return Err(2);
        }
    };
    let opts = ParseOptions {
        active_profile: profile,
        inherited_env: std::env::vars().collect(),
        running_experimental_native_tabs: None,
    };
    let res = parse_config_str(&raw, &opts);
    if !res.allow_reload_config() {
        for e in &res.errors {
            eprintln!("{}", e.format_upstream());
        }
        return Err(2);
    }
    Ok(res.active_config().clone())
}

#[cfg(unix)]
async fn run_mock_daemon_async(flags: DaemonCliFlags) -> u8 {
    use std::sync::Arc;

    use aero_daemon::{
        BrainConfig, CONFIG_WATCH_DEBOUNCE, DaemonHandle, DiskWalWriter, HeadlessMockBackend,
        PlanCoordinator, PlanCoordinatorConfig, spawn_config_watcher,
    };
    use aero_ipc::server::{IpcServer, IpcServerConfig};
    use aero_ipc::subscribe::SubscriberHub;
    use aero_ipc::unix_sec::resolve_default_socket_path;
    use aero_platform::{CoordSpace, MonitorInfo, Rect};

    let profile = default_host_profile();
    let synthesized = match load_startup_config(flags.config_path.as_deref(), profile) {
        Ok(cfg) => cfg,
        Err(code) => return code,
    };

    let socket_path = match flags.socket_path {
        Some(p) => p,
        None => match resolve_default_socket_path() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("ERROR: cannot resolve IPC socket path: {err}");
                return 2;
            }
        },
    };
    let wal_path = match flags.wal_path {
        Some(p) => p,
        None => match resolve_default_wal_path() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("ERROR: cannot resolve WAL path: {err}");
                return 2;
            }
        },
    };

    let hub = SubscriberHub::new();
    let mut ipc_cfg = IpcServerConfig::new(socket_path, env!("CARGO_PKG_VERSION"));
    ipc_cfg.require_session_token = synthesized.ipc.require_session_token;
    ipc_cfg.compat_tmp_socket = flags.compat_tmp_socket;
    ipc_cfg.read_only = flags.read_only;

    let server = match IpcServer::bind(ipc_cfg, Arc::clone(&hub)) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("ERROR: failed to bind IPC server: {err}");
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

    let auto_reload = synthesized.auto_reload_config;
    let watch_config_path = flags.config_path.clone();

    let brain_cfg = BrainConfig {
        profile,
        config: synthesized,
        config_path: flags.config_path,
        monitors: vec![MonitorInfo {
            id: "mock-display-1".to_owned(),
            name: "Mock Primary Display".to_owned(),
            is_primary: true,
            rect: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1080),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            tiling_height_inset: 0,
        }],
        read_only: flags.read_only,
        server_version_and_hash: env!("CARGO_PKG_VERSION").to_owned(),
        sync_plan_execution: false,
    };

    let handle = DaemonHandle::spawn(brain_cfg, backend.clone(), coordinator, hub);
    backend.attach_handle(handle.clone());

    let _watcher_guard = if auto_reload && !flags.read_only {
        watch_config_path.and_then(|path| {
            let reload_handle = handle.clone();
            spawn_config_watcher(&path, CONFIG_WATCH_DEBOUNCE, move || {
                reload_handle.try_trigger_config_reload();
            })
            .ok()
        })
    } else {
        None
    };

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let _shutdown_keepalive = shutdown_tx;
    if let Err(err) = server.serve(Arc::new(handle), shutdown_rx).await {
        eprintln!("ERROR: IPC server terminated with error: {err}");
        return 2;
    }
    0
}

#[cfg(unix)]
const fn default_host_profile() -> aero_config::TargetProfile {
    #[cfg(target_os = "macos")]
    {
        aero_config::TargetProfile::MacOs
    }
    #[cfg(not(target_os = "macos"))]
    {
        aero_config::TargetProfile::LinuxX11
    }
}

fn main() -> StdExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    StdExitCode::from(run_args(&args))
}

#[cfg(test)]
mod tests {
    use super::run_args;

    #[test]
    fn daemon_version_and_help_exit_zero_and_invalid_flags_exit_two() {
        assert_eq!(run_args(&["-h".to_owned()]), 0);
        assert_eq!(run_args(&["--help".to_owned()]), 0);
        assert_eq!(run_args(&["-v".to_owned()]), 0);
        assert_eq!(run_args(&["--version".to_owned()]), 0);
        assert_eq!(run_args(&["--bogus".to_owned()]), 2);
        assert_eq!(run_args(&["--help".to_owned(), "--bogus".to_owned()]), 2);
    }
}
