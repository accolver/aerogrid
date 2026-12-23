#![forbid(unsafe_code)]

#[cfg(unix)]
struct WatchdogTestFixture {
    _tmp: tempfile::TempDir,
    symlink_watchdog: std::path::PathBuf,
    sock_path: std::path::PathBuf,
    wal_path: std::path::PathBuf,
    marker_path: std::path::PathBuf,
    using_real_daemon: bool,
}

#[cfg(unix)]
fn setup_watchdog_fixture() -> WatchdogTestFixture {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    let watchdog_bin = PathBuf::from(env!("CARGO_BIN_EXE_aerogrid-watchdog"));
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_dir = tmp.path().join("run");
    assert!(std::fs::create_dir_all(&sock_dir).is_ok());
    assert!(std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).is_ok());
    let sock_path = sock_dir.join("s.sock");
    let wal_path = tmp.path().join("recovery.json");

    // Place a copy of `aerogrid-watchdog` inside a private bin directory alongside a sibling
    // `aerogrid-daemon` executable (real compiled workspace `aerogrid-daemon` when present in `target/debug`,
    // verifying `canonicalize(current_exe()) -> sibling aerogrid-daemon` with zero `--recover-bin` flag!).
    let bin_dir = tmp.path().join("bin");
    assert!(std::fs::create_dir_all(&bin_dir).is_ok());
    let copied_watchdog = bin_dir.join("aerogrid-watchdog");
    if let Err(err) = std::fs::copy(&watchdog_bin, &copied_watchdog) {
        panic!(
            "failed to copy watchdog from {} to {}: {err}",
            watchdog_bin.display(),
            copied_watchdog.display()
        );
    }
    let marker_path = tmp.path().join("recovered.args");

    let real_aerogrid_daemon = watchdog_bin.with_file_name("aerogrid-daemon");
    let using_real_daemon = real_aerogrid_daemon.is_file();
    let sibling_daemon = bin_dir.join("aerogrid-daemon");
    if using_real_daemon {
        assert!(symlink(&real_aerogrid_daemon, &sibling_daemon).is_ok());
    } else {
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nexit 0\n",
            marker_path.display()
        );
        assert!(std::fs::write(&sibling_daemon, script).is_ok());
        assert!(
            std::fs::set_permissions(&sibling_daemon, std::fs::Permissions::from_mode(0o700))
                .is_ok()
        );
    }

    let symlink_watchdog = tmp.path().join("watchdog-link");
    assert!(symlink(&copied_watchdog, &symlink_watchdog).is_ok());
    WatchdogTestFixture {
        _tmp: tmp,
        symlink_watchdog,
        sock_path,
        wal_path,
        marker_path,
        using_real_daemon,
    }
}

#[cfg(unix)]
#[test]
fn aerogrid_daemon_watchdog_enforces_clean_sentinel_live_lock_standdown_and_real_sibling_recovery()
{
    use std::io::Write;
    use std::process::{Command, Stdio};

    use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};

    let fx = setup_watchdog_fixture();

    // 1. Clean-exit byte `b'C'` -> watchdog exits 0 WITHOUT invoking recovery!
    let mut clean_child = Command::new(&fx.symlink_watchdog)
        .args([
            "--socket",
            fx.sock_path.to_str().unwrap_or_default(),
            "--wal-path",
            fx.wal_path.to_str().unwrap_or_default(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn clean watchdog failed: {e}"));
    if let Some(mut stdin) = clean_child.stdin.take() {
        assert!(stdin.write_all(b"C").is_ok());
    }
    assert_eq!(
        clean_child
            .wait()
            .unwrap_or_else(|e| panic!("wait clean watchdog failed: {e}"))
            .code(),
        Some(0)
    );
    assert!(
        !fx.marker_path.exists(),
        "clean-exit sentinel must NOT trigger recovery"
    );

    // 2. Live replacement daemon holding `s.lock` -> watchdog stands down cleanly with exit 0
    //    and MUST NOT disrupt the live session or touch WAL (`C2`, `M6`)!
    let live_lock = match try_acquire_socket_lock(&fx.sock_path) {
        Ok(SocketLockAttempt::Acquired(g)) => g,
        other => panic!("expected test to acquire s.lock, got: {other:?}"),
    };
    assert!(std::fs::write(&fx.wal_path, b"untouched-live-wal").is_ok());
    let mut standdown_child = Command::new(&fx.symlink_watchdog)
        .args([
            "--socket",
            fx.sock_path.to_str().unwrap_or_default(),
            "--wal-path",
            fx.wal_path.to_str().unwrap_or_default(),
            "--parent-pid",
            "99999999",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn stand-down watchdog failed: {e}"));
    drop(standdown_child.stdin.take());
    assert_eq!(
        standdown_child
            .wait()
            .unwrap_or_else(|e| panic!("wait stand-down watchdog failed: {e}"))
            .code(),
        Some(0)
    );
    assert_eq!(
        std::fs::read(&fx.wal_path).unwrap_or_default(),
        b"untouched-live-wal",
        "watchdog MUST stand down without running recovery when a live daemon holds s.lock"
    );
    drop(live_lock);
    let _ = std::fs::remove_file(&fx.wal_path);

    // 3. Pipe EOF without `b'C'` while `s.lock` is free -> watchdog acquires `s.lock`, passes
    //    `--recover-only --watchdog-holds-lock`, and exits 0 cleanly!
    let mut crash_child = Command::new(&fx.symlink_watchdog)
        .args([
            "--socket",
            fx.sock_path.to_str().unwrap_or_default(),
            "--wal-path",
            fx.wal_path.to_str().unwrap_or_default(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn crash watchdog failed: {e}"));
    drop(crash_child.stdin.take());
    assert_eq!(
        crash_child
            .wait()
            .unwrap_or_else(|e| panic!("wait crash watchdog failed: {e}"))
            .code(),
        Some(0)
    );
    if !fx.using_real_daemon {
        let recorded = std::fs::read_to_string(&fx.marker_path)
            .unwrap_or_else(|e| panic!("watchdog did not invoke sibling aerogrid-daemon: {e}"));
        assert!(recorded.contains("--recover-only"), "args: {recorded}");
        assert!(
            recorded.contains("--watchdog-holds-lock"),
            "args: {recorded}"
        );
        assert!(recorded.contains("--wal-path"), "args: {recorded}");
    }
}
