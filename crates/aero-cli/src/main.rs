#![forbid(unsafe_code)]

//! Thin `< 5 ms` synchronous CLI client (`aerospace`).
//!
//! Strictly depends ONLY on `aero-cli-args` and `aero-ipc` (zero Tokio, zero OS-windowing,
//! zero D-Bus crates — enforced mechanically by `cargo xtask verify-deps`).

use std::io::{self, BufRead, IsTerminal, Write};
use std::process::{Command, ExitCode as StdExitCode};

use aero_cli_args::{CmdArgs, ExitCode, ParsedCmd, parse_cmd_args};
use aero_ipc::{ClientRequest, MAX_REQUEST_FRAME_BYTES, MAX_STDIN_LINES, PROTOCOL_VERSION_V2};

fn dispatch(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None => {
            eprintln!("USAGE: aerospace [-h|--help] [-v|--version] <subcommand> [<args>...]");
            ExitCode::Error.as_i32()
        }
        Some("-h" | "--help") if args.len() == 1 => {
            println!(
                "aerospace {} (IPC protocol v{PROTOCOL_VERSION_V2})\n\
                 USAGE: aerospace [-h|--help] [-v|--version] <subcommand> [<args>...]",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::Success.as_i32()
        }
        Some("-v" | "--version") if args.len() == 1 => {
            println!(
                "aerospace CLI client version: {}",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::Success.as_i32()
        }
        // Matches upstream `_main.swift`: `true` and `false` short-circuit locally without IPC.
        Some("true") if args.len() == 1 => ExitCode::Success.as_i32(),
        Some("false") if args.len() == 1 => ExitCode::False.as_i32(),
        Some(_) => dispatch_command(args),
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
        CmdArgs::InstallBridge { target, .. } => {
            eprintln!(
                "ERROR: install-bridge ({target:?}) ships in v0.5.0 with Linux Wayland bridges"
            );
            return ExitCode::Error.as_i32();
        }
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
    let workspace = std::env::var("AEROSPACE_WORKSPACE")
        .ok()
        .filter(|v| !v.is_empty());

    let request = ClientRequest::new(args.to_vec(), stdin_data, window_id, workspace);
    send_over_ipc(&cmd, &request)
}

fn read_env_window_id() -> Result<Option<u64>, String> {
    let Ok(raw) = std::env::var("AEROSPACE_WINDOW_ID") else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<u64>()
        .map(Some)
        .map_err(|_| format!("Invalid <window-id> '{raw}' specified in AEROSPACE_WINDOW_ID"))
}

fn collect_stdin(cmd: &CmdArgs) -> Result<String, String> {
    let stdin_is_piped = !io::stdin().is_terminal();
    let should_read = match cmd {
        CmdArgs::Workspace {
            target,
            explicit_stdin,
            ..
        }
        | CmdArgs::MoveNodeToWorkspace {
            target,
            explicit_stdin,
            ..
        } if target.is_relative() => match (stdin_is_piped, explicit_stdin) {
            (true, None) => {
                return Err(
                    "When stdin is piped into relative workspace/move-node-to-workspace, explicitly pass --stdin or --no-stdin"
                        .to_owned(),
                );
            }
            (_, Some(true)) => true,
            _ => false,
        },
        CmdArgs::Eval {
            use_stdin: true, ..
        } => true,
        _ => false,
    };

    if !should_read {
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

fn run_local_recover_windows() -> i32 {
    let daemon_bin = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            let sibling = exe.with_file_name(if cfg!(windows) {
                "aerospaced.exe"
            } else {
                "aerospaced"
            });
            sibling.is_file().then_some(sibling)
        })
        .unwrap_or_else(|| {
            std::path::PathBuf::from(if cfg!(windows) {
                "aerospaced.exe"
            } else {
                "aerospaced"
            })
        });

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
    let env_require_token = std::env::var("AEROSPACE_REQUIRE_SESSION_TOKEN")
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
            // Piping `aerospace subscribe ... | head -n 1` closes stdout cleanly with BrokenPipe.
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

#[cfg(not(unix))]
fn send_over_ipc(_cmd: &CmdArgs, _request: &ClientRequest) -> i32 {
    if let Ok(override_path) = std::env::var("AEROSPACE_SOCKET") {
        if !override_path.is_empty() {
            if let Err(err) = aero_ipc::validate_windows_pipe_path(&override_path) {
                eprintln!("ERROR: {err}");
                return ExitCode::Error.as_i32();
            }
        }
    }
    eprintln!("ERROR: Windows Named Pipe transport ships in v0.6.0");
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
