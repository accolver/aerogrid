#![forbid(unsafe_code)]

//! Dedicated Layer-2 crash-recovery pipe monitor (`aerogrid-watchdog`, `TDD.md §10.2`, `C1`, `C4`).
//!
//! Strictly minimal: depends ONLY on `aero-ipc` (default features) — **zero Tokio, zero `AppKit`,
//! zero AX, zero `notify`, zero OS-windowing crates**. Bundled inside
//! `AeroGrid.app/Contents/MacOS/aerogrid-watchdog` so `killall AeroGridDaemon` cannot kill it,
//! and on unexpected parent death (`SIGKILL` / abort) it holds `s.lock` while invoking:
//! - macOS bundled: `/usr/bin/open -g -n -W <canonical_bundle> --args --recover-only [--wal-path <p>]`
//! - macOS unbundled dev / Linux: `<sibling aerogrid-daemon> --recover-only [--wal-path <p>] [--display <d>]`

use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Default, PartialEq, Eq)]
struct WatchdogFlags {
    help: bool,
    version: bool,
    socket_path: Option<PathBuf>,
    wal_path: Option<PathBuf>,
    display: Option<String>,
    parent_pid: Option<u32>,
}

fn parse_flags(args: &[String]) -> Result<WatchdogFlags, String> {
    let mut flags = WatchdogFlags::default();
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
            "--display" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "--display requires a display string".to_owned())?;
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
            other => {
                return Err(format!("unknown watchdog argument '{other}'"));
            }
        }
        idx += 1;
    }
    Ok(flags)
}

fn run_args(args: &[String]) -> u8 {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(err) => {
            eprintln!("ERROR: {err}");
            return 2;
        }
    };
    if flags.help {
        println!(
            "aerogrid-watchdog {}\n\
             USAGE: aerogrid-watchdog [--socket <path>] [--wal-path <path>] \
             [--parent-pid <pid>] [--display <d>]",
            env!("CARGO_PKG_VERSION")
        );
        return 0;
    }
    if flags.version {
        println!("aerogrid-watchdog {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    run_watchdog(&flags)
}

#[cfg(unix)]
fn run_watchdog(flags: &WatchdogFlags) -> u8 {
    use std::io::{ErrorKind, Read};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use aero_ipc::unix_sec::{
        SocketLockAttempt, is_unix_pid_alive, resolve_default_socket_path, try_acquire_socket_lock,
    };

    // 1. Block on inherited stdin pipe until parent sends clean-exit byte `b'C'` OR dies (EOF).
    //    Retry on `EINTR` so suspend/resume signals never disarm the watchdog mid-session (`C5`).
    let mut buf = [0u8; 1];
    loop {
        match std::io::stdin().read(&mut buf) {
            Ok(1) if buf[0] == b'C' => return 0,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Ok(_) | Err(_) => break,
        }
    }

    // 2. Parent exited without clean-exit sentinel (`SIGKILL`/abort). Acquire non-blocking `s.lock`
    //    with bounded SMP retry checking `is_unix_pid_alive`, standing down if a live replacement
    //    daemon already holds `s.lock` (`C4`).
    let socket_path = match &flags.socket_path {
        Some(p) => p.clone(),
        None => match resolve_default_socket_path() {
            Ok(p) => p,
            Err(_) => return 2,
        },
    };
    let (_wait_tx, wait_rx) = mpsc::channel::<()>();
    let deadline = Instant::now() + Duration::from_millis(500);
    let min_grace_until = Instant::now() + Duration::from_millis(80);
    let lock_guard = loop {
        match try_acquire_socket_lock(&socket_path) {
            Ok(SocketLockAttempt::Acquired(guard)) => break Some(guard),
            Ok(SocketLockAttempt::DirectoryMissing) => break None,
            Ok(SocketLockAttempt::HeldByAnotherProcess) => {
                let parent_still_exiting = flags.parent_pid.is_some_and(is_unix_pid_alive);
                let now = Instant::now();
                if now >= deadline || (!parent_still_exiting && now >= min_grace_until) {
                    return 0;
                }
                let _ = wait_rx.recv_timeout(Duration::from_millis(10));
            }
            Err(_) => return 2,
        }
    };

    // 3. Launch `--recover-only` while holding `lock_guard` (`s.lock`) with a bounded 10s cap so
    //    a restarted daemon cannot race recovery AND a wedged recovery cannot hold `s.lock` forever (`C2`, `C4`).
    let holds_lock = lock_guard.is_some();
    let mut cmd = build_recovery_command(flags, holds_lock);
    cmd.stdin(Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("ERROR: aerogrid-watchdog failed to launch recovery: {err}");
            return 2;
        }
    };

    let code = wait_child_bounded(&mut child, Duration::from_secs(10));
    drop(lock_guard);
    code
}

#[cfg(unix)]
fn build_recovery_command(flags: &WatchdogFlags, holds_lock: bool) -> std::process::Command {
    use std::process::Command;

    #[cfg(target_os = "macos")]
    {
        let bundle = std::env::current_exe()
            .ok()
            .and_then(|exe| aero_ipc::resolve_enclosing_app_bundle(&exe))
            .filter(|path| path.is_absolute());
        if let Some(bundle) = bundle {
            let mut cmd = Command::new("/usr/bin/open");
            cmd.args(["-g", "-n", "-W"]).arg(&bundle).arg("--args");
            append_recover_args(&mut cmd, flags, holds_lock);
            return cmd;
        }
    }

    // Resolve sibling `aerogrid-daemon` via `canonicalize(current_exe())` first so symlinked installs
    // find the matching daemon binary (`LOW`).
    let daemon_bin = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            let canonical = std::fs::canonicalize(&exe).unwrap_or(exe);
            let sibling = canonical.with_file_name("aerogrid-daemon");
            sibling.is_file().then_some(sibling)
        })
        .unwrap_or_else(|| PathBuf::from("aerogrid-daemon"));

    let mut cmd = Command::new(daemon_bin);
    append_recover_args(&mut cmd, flags, holds_lock);
    cmd
}

#[cfg(unix)]
fn append_recover_args(cmd: &mut std::process::Command, flags: &WatchdogFlags, holds_lock: bool) {
    cmd.arg("--recover-only");
    if holds_lock {
        // Tell `--recover-only` that watchdog already holds `s.lock` (avoids macOS zombie / Linux
        // SMP false refusal while STILL enforcing Guard 1 boot-ID validation, `C2`).
        cmd.arg("--watchdog-holds-lock");
    }
    if let Some(ref wal) = flags.wal_path {
        cmd.arg("--wal-path").arg(wal);
    }
    if let Some(ref display) = flags.display {
        cmd.arg("--display").arg(display);
    }
    if let Some(ref sock) = flags.socket_path {
        cmd.arg("--socket").arg(sock);
    }
}

#[cfg(unix)]
fn wait_child_bounded(child: &mut std::process::Child, max_wait: std::time::Duration) -> u8 {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let (_tx, rx) = mpsc::channel::<()>();
    let deadline = Instant::now() + max_wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return u8::try_from(status.code().unwrap_or(2).clamp(0, 255)).unwrap_or(2);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return 2;
                }
                let _ = rx.recv_timeout(Duration::from_millis(20));
            }
            Err(_) => return 2,
        }
    }
}

#[cfg(not(unix))]
fn run_watchdog(flags: &WatchdogFlags) -> u8 {
    let _ = (
        &flags.socket_path,
        &flags.wal_path,
        &flags.display,
        &flags.parent_pid,
    );
    eprintln!(
        "ERROR: aerogrid-watchdog is a Unix crash-recovery helper (Windows uses aerogrid-daemon.exe --watchdog)"
    );
    2
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(run_args(&args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_cli_flag_parser_handles_valid_and_invalid_args() {
        assert_eq!(run_args(&["--help".to_owned()]), 0);
        assert_eq!(run_args(&["--version".to_owned()]), 0);
        assert_eq!(run_args(&["--help".to_owned(), "--extra".to_owned()]), 2);
        assert_eq!(run_args(&["--bogus".to_owned()]), 2);
        assert_eq!(
            run_args(&["--parent-pid".to_owned(), "not-a-pid".to_owned()]),
            2
        );

        let parsed = parse_flags(&[
            "--socket".to_owned(),
            "/var/run/s.sock".to_owned(),
            "--wal-path".to_owned(),
            "/var/state/recovery.json".to_owned(),
            "--parent-pid".to_owned(),
            "1234".to_owned(),
            "--display".to_owned(),
            ":99".to_owned(),
        ]);
        assert_eq!(
            parsed,
            Ok(WatchdogFlags {
                help: false,
                version: false,
                socket_path: Some(PathBuf::from("/var/run/s.sock")),
                wal_path: Some(PathBuf::from("/var/state/recovery.json")),
                display: Some(":99".to_owned()),
                parent_pid: Some(1234),
            })
        );
    }
}
