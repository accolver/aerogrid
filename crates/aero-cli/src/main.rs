#![forbid(unsafe_code)]

//! Thin `< 5 ms` synchronous CLI client (`aerogrid`).
//!
//! Strictly depends ONLY on `aero-cli-args` and `aero-ipc` (zero Tokio, zero OS-windowing,
//! zero D-Bus crates — enforced mechanically by `cargo xtask verify-deps`).

#[cfg(unix)]
use std::io::Write;
use std::io::{self, BufRead, IsTerminal};
use std::process::{Command, ExitCode as StdExitCode};

use aero_cli_args::{CmdArgs, ExitCode, ParsedCmd, parse_cmd_args};
use aero_ipc::{ClientRequest, MAX_REQUEST_FRAME_BYTES, MAX_STDIN_LINES, PROTOCOL_VERSION_V2};

fn dispatch(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None => {
            eprintln!("USAGE: aerogrid [-h|--help] [-v|--version] <subcommand> [<args>...]");
            ExitCode::Error.as_i32()
        }
        Some("-h" | "--help") if args.len() == 1 => {
            println!(
                "aerogrid {} (IPC protocol v{PROTOCOL_VERSION_V2})\n\
                 USAGE: aerogrid [-h|--help] [-v|--version] <subcommand> [<args>...]\n\
                 Use <subcommand> --help for syntax.\n\
                 agent  Discover commands, call tools and edit TOML as JSON\n\
                 mcp    Start a local MCP server on stdin/stdout (inspection by default)",
                env!("CARGO_PKG_VERSION")
            );
            for kind in aero_cli_args::CmdKind::ALL {
                if *kind != aero_cli_args::CmdKind::ExecAndForget {
                    println!("  {}", kind.as_str());
                }
            }
            ExitCode::Success.as_i32()
        }
        Some("mcp" | "agent") => launch_agent(args).unwrap_or_else(|err| {
            eprintln!("ERROR: cannot launch AeroGrid agent host beside the CLI: {err}");
            ExitCode::Error.as_i32()
        }),
        Some("-v" | "--version") if args.len() == 1 => {
            println!("aerogrid CLI client version: {}", env!("CARGO_PKG_VERSION"));
            ExitCode::Success.as_i32()
        }
        // Matches upstream `_main.swift`: `true` and `false` short-circuit locally without IPC.
        Some("true") if args.len() == 1 => ExitCode::Success.as_i32(),
        Some("false") if args.len() == 1 => ExitCode::False.as_i32(),
        Some(_) => dispatch_command(args),
    }
}

fn launch_agent(args: &[String]) -> io::Result<i32> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let dir = exe.parent().ok_or(io::ErrorKind::InvalidInput)?;
    // Windows MSI daemons may have UIAccess. Settings always runs without it.
    let name = if cfg!(windows) {
        "aerogrid-settings.exe"
    } else if cfg!(target_os = "macos") && dir.ends_with("Contents/MacOS") {
        "AeroGridDaemon"
    } else {
        "aerogrid-daemon"
    };
    let host = dir.join(name);
    if host.canonicalize()? != host {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut command = Command::new(host);
    command.arg("--agent").args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec())
    }
    #[cfg(not(unix))]
    {
        use std::process::Stdio;
        Ok(command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?
            .code()
            .unwrap_or(2))
    }
}

fn dispatch_command(args: &[String]) -> i32 {
    let cmd = match parse_cmd_args(args) {
        ParsedCmd::Help(help) => {
            println!("{help}");
            return ExitCode::Success.as_i32();
        }
        ParsedCmd::Failure { msg, exit_code } => {
            eprintln!("ERROR: {msg}");
            return exit_code.as_i32();
        }
        ParsedCmd::Cmd(cmd) => cmd,
    };

    // Host operational commands execute locally without requiring a live daemon (`TDD.md §10.2`).
    match &cmd {
        CmdArgs::RecoverWindows => return run_local_recover_windows(),
        CmdArgs::InstallBridge {
            target,
            resolve_conflicts,
        } => return run_local_install_bridge(*target, *resolve_conflicts),
        _ => {}
    }

    let stdin_data = match collect_stdin(&cmd) {
        Ok(data) => data,
        Err(err_msg) => {
            eprintln!("ERROR: {err_msg}");
            return ExitCode::Error.as_i32();
        }
    };

    let window_id = match read_env_window_id() {
        Ok(id) => id,
        Err(msg) => {
            eprintln!("ERROR: {msg}");
            return ExitCode::Error.as_i32();
        }
    };
    let workspace = std::env::var("AEROGRID_WORKSPACE")
        .ok()
        .filter(|v| !v.is_empty());

    let request = ClientRequest::new(args.to_vec(), stdin_data, window_id, workspace);
    send_over_ipc(&cmd, &request)
}

fn read_env_window_id() -> Result<Option<u64>, String> {
    let Ok(raw) = std::env::var("AEROGRID_WINDOW_ID") else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<u64>()
        .map(Some)
        .map_err(|_| format!("Invalid <window-id> '{raw}' specified in AEROGRID_WINDOW_ID"))
}

fn collect_stdin(cmd: &CmdArgs) -> Result<String, String> {
    let stdin_is_piped = !io::stdin().is_terminal();
    if !cmd.expects_stdin(stdin_is_piped)? {
        return Ok(String::new());
    }
    read_capped_stdin(io::stdin().lock(), MAX_STDIN_LINES, MAX_REQUEST_FRAME_BYTES)
}

fn read_capped_stdin<R: BufRead>(
    reader: R,
    max_lines: usize,
    max_bytes: usize,
) -> Result<String, String> {
    let mut limited = reader.take((max_bytes as u64).saturating_add(1));
    let mut out = String::new();
    let mut line = String::new();
    let mut count = 0usize;
    loop {
        line.clear();
        let n = limited
            .read_line(&mut line)
            .map_err(|err| format!("failed to read stdin: {err}"))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(format!(
                "stdin exceeds maximum byte limit of {max_bytes} bytes"
            ));
        }
        count += 1;
        if count > max_lines {
            return Err(format!("stdin exceeds maximum limit of {max_lines} lines"));
        }
        out.push_str(&line);
    }
    Ok(out)
}

fn run_local_install_bridge(target: aero_cli_args::BridgeTarget, resolve_conflicts: bool) -> i32 {
    let target_str = match target {
        aero_cli_args::BridgeTarget::Gnome => "gnome",
        aero_cli_args::BridgeTarget::Kde => "kde",
    };
    let exe = std::env::current_exe()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let daemon_bin = exe
        .as_deref()
        .and_then(|p| p.parent())
        .map(|dir| {
            dir.join(if cfg!(windows) {
                "aerogrid-daemon.exe"
            } else {
                "aerogrid-daemon"
            })
        })
        .filter(|p| p.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("aerogrid-daemon"));

    let mut cmd = Command::new(&daemon_bin);
    cmd.args(["--install-bridge", target_str]);
    if resolve_conflicts {
        cmd.arg("--resolve-conflicts");
    }
    match cmd.status() {
        Ok(status) => status.code().unwrap_or(ExitCode::Error.as_i32()),
        Err(err) => {
            eprintln!(
                "ERROR: failed to launch '{}' --install-bridge {target_str}: {err}",
                daemon_bin.display()
            );
            ExitCode::Error.as_i32()
        }
    }
}

fn run_local_recover_windows() -> i32 {
    #[cfg(unix)]
    {
        run_local_recover_windows_unix()
    }
    #[cfg(not(unix))]
    {
        let exe = std::env::current_exe()
            .ok()
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
        let target = aero_ipc::resolve_cli_recovery_launch(exe.as_deref(), None);
        let daemon_bin = match target {
            aero_ipc::RecoveryLaunchTarget::DaemonBinary(p)
            | aero_ipc::RecoveryLaunchTarget::MacOsAppBundle(p) => p,
        };
        match Command::new(&daemon_bin).arg("--recover-only").status() {
            Ok(status) => status.code().unwrap_or(ExitCode::Error.as_i32()),
            Err(err) => {
                eprintln!(
                    "ERROR: failed to launch '{}' --recover-only: {err}",
                    daemon_bin.display()
                );
                ExitCode::Error.as_i32()
            }
        }
    }
}

#[cfg(unix)]
fn wait_recovery_child_bounded(
    child: &mut std::process::Child,
    max_wait: std::time::Duration,
    target: &aero_ipc::RecoveryLaunchTarget,
) -> Result<std::process::ExitStatus, i32> {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let (_tx, rx) = mpsc::channel::<()>();
    let deadline = Instant::now() + max_wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    eprintln!("ERROR: recovery process timed out after 15s ({target:?})");
                    return Err(ExitCode::Error.as_i32());
                }
                let _ = rx.recv_timeout(Duration::from_millis(20));
            }
            Err(err) => {
                eprintln!("ERROR: failed waiting for recovery process: {err}");
                return Err(ExitCode::Error.as_i32());
            }
        }
    }
}

#[cfg(unix)]
fn emit_recovery_fallback(
    child: &mut std::process::Child,
    exit_status: std::process::ExitStatus,
    target: &aero_ipc::RecoveryLaunchTarget,
    status_path: &std::path::Path,
) -> i32 {
    use std::io::Read;

    let mut stdout_buf = Vec::new();
    if let Some(out) = child.stdout.take() {
        let _ = out
            .take(aero_ipc::MAX_RECOVERY_STATUS_BYTES as u64)
            .read_to_end(&mut stdout_buf);
    }
    let mut stderr_buf = Vec::new();
    if let Some(err_stream) = child.stderr.take() {
        let _ = err_stream
            .take(aero_ipc::MAX_RECOVERY_STATUS_BYTES as u64)
            .read_to_end(&mut stderr_buf);
    }
    let stdout = String::from_utf8_lossy(&stdout_buf);
    let stderr = String::from_utf8_lossy(&stderr_buf);
    if !stdout.is_empty() {
        print!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    if matches!(target, aero_ipc::RecoveryLaunchTarget::MacOsAppBundle(_)) {
        eprintln!(
            "ERROR: macOS recovery bundle exited without writing status file '{}'",
            status_path.display()
        );
        return ExitCode::Error.as_i32();
    }
    exit_status.code().unwrap_or(ExitCode::Error.as_i32())
}

#[cfg(unix)]
fn build_recovery_command(
    target: &aero_ipc::RecoveryLaunchTarget,
    status_path: &std::path::Path,
) -> Result<Command, i32> {
    use std::process::Stdio;

    use aero_ipc::RecoveryLaunchTarget;

    let mut cmd = match target {
        RecoveryLaunchTarget::MacOsAppBundle(bundle) => {
            if !bundle.is_absolute() {
                eprintln!(
                    "ERROR: refusing non-absolute macOS app bundle path '{}'",
                    bundle.display()
                );
                return Err(ExitCode::Error.as_i32());
            }
            let mut c = Command::new("/usr/bin/open");
            c.args(["-g", "-n", "-W"])
                .arg(bundle)
                .args(["--args", "--recover-only", "--status-file"])
                .arg(status_path);
            c
        }
        RecoveryLaunchTarget::DaemonBinary(bin) => {
            let mut c = Command::new(bin);
            c.args(["--recover-only", "--status-file"]).arg(status_path);
            c
        }
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(cmd)
}

#[cfg(unix)]
fn run_local_recover_windows_unix() -> i32 {
    use std::io::ErrorKind;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use aero_ipc::unix_sec::{
        read_private_file_0600_bounded, resolve_current_user_home_dir, resolve_private_state_dir,
    };
    use aero_ipc::{MAX_RECOVERY_STATUS_BYTES, RecoveryStatusReport, resolve_cli_recovery_launch};

    struct StatusFileGuard(PathBuf);
    impl Drop for StatusFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let state_dir = match resolve_private_state_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("ERROR: cannot resolve private state directory for recovery: {err}");
            return ExitCode::Error.as_i32();
        }
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let status_path = state_dir.join(format!("recover-{}-{nanos}.json", std::process::id()));
    let _ = std::fs::remove_file(&status_path);
    let _guard = StatusFileGuard(status_path.clone());

    let exe = std::env::current_exe()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty() && std::path::Path::new(v).is_absolute())
        .map(PathBuf::from)
        .or_else(|| resolve_current_user_home_dir().ok());
    let target = resolve_cli_recovery_launch(exe.as_deref(), home.as_deref());

    let mut cmd = match build_recovery_command(&target, &status_path) {
        Ok(c) => c,
        Err(code) => return code,
    };

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("ERROR: failed to launch recovery ({target:?}): {err}");
            return ExitCode::Error.as_i32();
        }
    };

    let exit_status =
        match wait_recovery_child_bounded(&mut child, Duration::from_secs(15), &target) {
            Ok(status) => status,
            Err(code) => return code,
        };

    match read_private_file_0600_bounded(&status_path, MAX_RECOVERY_STATUS_BYTES) {
        Ok(bytes) => match RecoveryStatusReport::from_json_bytes(&bytes) {
            Ok(report) => {
                if report.ok {
                    println!("{}", report.message);
                } else {
                    eprintln!("ERROR: {}", report.message);
                }
                report.exit_code
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
                ExitCode::Error.as_i32()
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => {
            emit_recovery_fallback(&mut child, exit_status, &target, &status_path)
        }
        Err(err) => {
            // Hard-fail on PermissionDenied (symlink/wrong mode/FIFO) or InvalidData (>64 KiB, `M6`)!
            eprintln!(
                "ERROR: invalid recovery status file '{}': {err}",
                status_path.display()
            );
            ExitCode::Error.as_i32()
        }
    }
}

#[cfg(unix)]
fn send_over_ipc(cmd: &CmdArgs, request: &ClientRequest) -> i32 {
    use aero_ipc::client::{IpcClient, IpcClientConfig, IpcClientError};
    use aero_ipc::unix_sec::resolve_default_socket_path;

    let socket_path = match resolve_default_socket_path() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("ERROR: failed to resolve IPC socket path: {err}");
            return ExitCode::Error.as_i32();
        }
    };
    let sibling_token_present = socket_path
        .parent()
        .is_some_and(|dir| dir.join("session.token").exists());
    let env_require_token = std::env::var("AEROGRID_REQUIRE_SESSION_TOKEN")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let mut client_cfg = IpcClientConfig::new(socket_path);
    client_cfg.require_session_token = sibling_token_present || env_require_token;
    let client = IpcClient::new(client_cfg);

    if matches!(cmd, CmdArgs::Subscribe { .. }) {
        let mut stdout = io::stdout().lock();
        let res = client.subscribe(request, |line| {
            writeln!(stdout, "{line}")?;
            stdout.flush()
        });
        return match res {
            Ok(()) => ExitCode::Success.as_i32(),
            // Piping `aerogrid subscribe ... | head -n 1` closes stdout cleanly with BrokenPipe.
            Err(IpcClientError::Io(err)) if err.kind() == io::ErrorKind::BrokenPipe => {
                ExitCode::Success.as_i32()
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
                ExitCode::Error.as_i32()
            }
        };
    }

    match client.send_request(request) {
        Ok(answer) => {
            if !answer.stdout.is_empty() {
                print!("{}", answer.stdout);
                if !answer.stdout.ends_with('\n') {
                    println!();
                }
            }
            if !answer.stderr.is_empty() {
                eprint!("{}", answer.stderr);
                if !answer.stderr.ends_with('\n') {
                    eprintln!();
                }
            }
            answer.exit_code
        }
        Err(err) => {
            eprintln!("ERROR: {err}");
            ExitCode::Error.as_i32()
        }
    }
}

#[cfg(windows)]
fn send_over_ipc(cmd: &CmdArgs, request: &ClientRequest) -> i32 {
    use std::io::Write;
    use std::path::PathBuf;

    use aero_ipc::client::{IpcClient, IpcClientConfig, IpcClientError};

    let pipe_path = match std::env::var("AEROGRID_SOCKET") {
        Ok(raw) if !raw.is_empty() => {
            if let Err(err) = aero_ipc::validate_windows_pipe_path(&raw) {
                eprintln!("ERROR: {err}");
                return ExitCode::Error.as_i32();
            }
            raw
        }
        _ => r"\\.\pipe\aerogrid".to_owned(),
    };
    let token_file_present =
        aero_ipc::win_sec::default_windows_session_token_path().is_ok_and(|p| p.exists());
    let env_require_token = std::env::var("AEROGRID_REQUIRE_SESSION_TOKEN")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let mut client_cfg = IpcClientConfig::new(PathBuf::from(pipe_path));
    client_cfg.require_session_token = token_file_present || env_require_token;
    let client = IpcClient::new(client_cfg);

    if matches!(cmd, CmdArgs::Subscribe { .. }) {
        let mut stdout = io::stdout().lock();
        let res = client.subscribe(request, |line| {
            writeln!(stdout, "{line}")?;
            stdout.flush()
        });
        return match res {
            Ok(()) => ExitCode::Success.as_i32(),
            Err(IpcClientError::Io(err)) if err.kind() == io::ErrorKind::BrokenPipe => {
                ExitCode::Success.as_i32()
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
                ExitCode::Error.as_i32()
            }
        };
    }

    match client.send_request(request) {
        Ok(answer) => {
            if !answer.stdout.is_empty() {
                print!("{}", answer.stdout);
                if !answer.stdout.ends_with('\n') {
                    println!();
                }
            }
            if !answer.stderr.is_empty() {
                eprint!("{}", answer.stderr);
                if !answer.stderr.ends_with('\n') {
                    eprintln!();
                }
            }
            answer.exit_code
        }
        Err(err) => {
            eprintln!("ERROR: {err}");
            ExitCode::Error.as_i32()
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn send_over_ipc(_cmd: &CmdArgs, _request: &ClientRequest) -> i32 {
    eprintln!("ERROR: IPC transport is not supported on this OS target");
    ExitCode::Error.as_i32()
}

fn main() -> StdExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = u8::try_from(dispatch(&args).clamp(0, 255)).unwrap_or(2);
    StdExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn cli_exit_codes_match_upstream_short_circuits_and_stdin_cap() {
        assert_eq!(dispatch(&[]), ExitCode::Error.as_i32());
        assert_eq!(dispatch(&["--help".to_owned()]), ExitCode::Success.as_i32());
        assert_eq!(
            dispatch(&["--version".to_owned()]),
            ExitCode::Success.as_i32()
        );
        assert_eq!(dispatch(&["true".to_owned()]), ExitCode::Success.as_i32());
        assert_eq!(dispatch(&["false".to_owned()]), ExitCode::False.as_i32());
        assert_eq!(
            dispatch(&["true".to_owned(), "extra".to_owned()]),
            ExitCode::Error.as_i32()
        );
        assert_eq!(
            dispatch(&["focus".to_owned(), "--help".to_owned()]),
            ExitCode::Success.as_i32()
        );

        let ok_lines = "ws1\nws2\n";
        assert_eq!(
            read_capped_stdin(Cursor::new(ok_lines), MAX_STDIN_LINES, 1024),
            Ok(ok_lines.to_owned())
        );
        let too_many = "w\n".repeat(MAX_STDIN_LINES + 1);
        assert!(read_capped_stdin(Cursor::new(too_many), MAX_STDIN_LINES, 1024 * 1024).is_err());
        let huge_single_line = "x".repeat(2048);
        assert!(read_capped_stdin(Cursor::new(huge_single_line), MAX_STDIN_LINES, 1024).is_err());
    }
}
