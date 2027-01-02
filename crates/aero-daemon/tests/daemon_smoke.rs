#![forbid(unsafe_code)]

use std::process::Command;

#[test]
fn aerogrid_daemon_binary_handles_help_version_and_invalid_flags() {
    let bin = env!("CARGO_BIN_EXE_aerogrid-daemon");

    for flag in ["-h", "--help"] {
        let res = Command::new(bin).arg(flag).output();
        assert!(res.is_ok());
        if let Ok(out) = res {
            assert_eq!(out.status.code(), Some(0));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("aerogrid-daemon "));
        }
    }

    for flag in ["-v", "--version"] {
        let res = Command::new(bin).arg(flag).output();
        assert!(res.is_ok());
        if let Ok(out) = res {
            assert_eq!(out.status.code(), Some(0));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("aerogrid-daemon "));
        }
    }

    let trailing = Command::new(bin).args(["--help", "--bogus"]).output();
    assert!(trailing.is_ok());
    if let Ok(out) = trailing {
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("ERROR:"));
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn aerogrid_daemon_auto_discovers_default_config_and_rejects_ambiguous_configs() {
    use std::path::Path;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    use aero_ipc::ClientRequest;
    use aero_ipc::client::{IpcClient, IpcClientConfig};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    async fn ipc(sock: &Path, args: &[&str]) -> aero_ipc::ServerAnswer {
        let sock_owned = sock.to_path_buf();
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        tokio::task::spawn_blocking(move || {
            let client = IpcClient::new(IpcClientConfig::new(sock_owned));
            client
                .send_request(&ClientRequest::new(owned_args, String::new(), None, None))
                .unwrap_or_else(|e| panic!("IPC failed: {e}"))
        })
        .await
        .unwrap_or_else(|e| panic!("IPC task panicked: {e}"))
    }

    async fn wait_ready(sock: &Path) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if sock.exists() {
                let sock_owned = sock.to_path_buf();
                let ok = tokio::task::spawn_blocking(move || {
                    let client = IpcClient::new(IpcClientConfig::new(sock_owned));
                    client
                        .send_request(&ClientRequest::new(
                            vec!["list-monitors".to_owned()],
                            String::new(),
                            None,
                            None,
                        ))
                        .is_ok()
                })
                .await
                .unwrap_or(false);
                if ok {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "mock aerogrid-daemon never became ready at {}",
            sock.display()
        );
    }

    let bin = env!("CARGO_BIN_EXE_aerogrid-daemon");
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    assert!(std::fs::create_dir_all(xdg.join("aerogrid")).is_ok());
    assert!(std::fs::create_dir_all(&home).is_ok());

    // Case 1: Start with NO user config (`DefaultEmbedded`), then dynamically create `~/.aerogrid.toml`
    // -> `reload-config` MUST discover it, watch it, reject later ambiguity, and fall back on delete (`H3`)!
    let sock1 = tmp.path().join("run1").join("s.sock");
    let wal1 = tmp.path().join("wal1").join("recovery.json");
    let child1 = Command::new(bin)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args([
            "--mock-backend",
            "--socket",
            sock1.to_str().unwrap_or_default(),
            "--wal-path",
            wal1.to_str().unwrap_or_default(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn case 1 failed: {e}"));
    let g1 = ChildGuard(child1);
    wait_ready(&sock1).await;
    assert_eq!(
        ipc(&sock1, &["config", "--config-path"]).await.stdout,
        "<built-in default>"
    );
    for (binding, expected) in [
        ("mode.main.binding.alt-minus", "resize smart -50"),
        ("mode.main.binding.alt-equal", "resize smart +50"),
    ] {
        let value = ipc(&sock1, &["config", "--get", binding]).await;
        assert_eq!(value.exit_code, 0);
        assert_eq!(value.stdout, expected);
    }
    let default_ws = ipc(&sock1, &["list-workspaces", "--all"]).await;
    assert_eq!(default_ws.exit_code, 0);
    assert!(
        default_ws.stdout.lines().count() >= 20,
        "embedded default-config.toml should load default workspaces, got: {}",
        default_ws.stdout
    );

    // Create `~/.aerogrid.toml` after startup and reload!
    let dotfile = home.join(".aerogrid.toml");
    assert!(
        std::fs::write(
            &dotfile,
            "config-version = 2\nauto-reload-config = true\npersistent-workspaces = ['1', 'late']\n[mode.main.binding]\nalt-h = 'focus left'\n",
        )
        .is_ok()
    );
    let late_reload = ipc(&sock1, &["reload-config"]).await;
    assert_eq!(
        late_reload.exit_code, 0,
        "late reload failed: {late_reload:?}"
    );
    assert_eq!(
        ipc(&sock1, &["config", "--config-path"]).await.stdout,
        dotfile.display().to_string()
    );
    assert!(
        ipc(&sock1, &["list-workspaces", "--all"])
            .await
            .stdout
            .contains("late")
    );

    // Introduce ambiguity at runtime -> `reload-config` MUST fail with exit 2 on stdout and keep old config!
    let xdg_cfg = xdg.join("aerogrid").join("aerogrid.toml");
    assert!(std::fs::write(&xdg_cfg, "config-version = 2\n").is_ok());
    let runtime_ambig = ipc(&sock1, &["reload-config"]).await;
    assert_eq!(runtime_ambig.exit_code, 2);
    assert!(
        runtime_ambig.stdout.contains("Ambiguous config error"),
        "expected ambiguity error on stdout, got: {runtime_ambig:?}"
    );

    // Remove both files -> `reload-config` falls back cleanly to embedded default!
    assert!(std::fs::remove_file(&dotfile).is_ok());
    assert!(std::fs::remove_file(&xdg_cfg).is_ok());
    let fallback_reload = ipc(&sock1, &["reload-config"]).await;
    assert_eq!(fallback_reload.exit_code, 0);
    assert_eq!(
        ipc(&sock1, &["config", "--config-path"]).await.stdout,
        "<built-in default>"
    );
    drop(g1);

    // Case 2: `$HOME/.aerogrid.toml` exists at startup -> auto-discovered, watched, and queryable via dotted keys!
    assert!(
        std::fs::write(
            &dotfile,
            "config-version = 2\nauto-reload-config = true\npersistent-workspaces = ['1', 'dev', 'ops']\n[mode.main.binding]\nalt-h = 'focus left'\n[mode.service.binding]\nesc = ['reload-config', 'mode main']\n",
        )
        .is_ok()
    );
    let sock2 = tmp.path().join("run2").join("s.sock");
    let wal2 = tmp.path().join("wal2").join("recovery.json");
    let child2 = Command::new(bin)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args([
            "--mock-backend",
            "--socket",
            sock2.to_str().unwrap_or_default(),
            "--wal-path",
            wal2.to_str().unwrap_or_default(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn case 2 failed: {e}"));
    let g2 = ChildGuard(child2);
    wait_ready(&sock2).await;
    assert_eq!(
        ipc(&sock2, &["config", "--config-path"]).await.stdout,
        dotfile.display().to_string()
    );
    let ws2 = ipc(&sock2, &["list-workspaces", "--all"]).await.stdout;
    assert!(ws2.contains("dev") && ws2.contains("ops"), "ws2: {ws2}");
    assert_eq!(
        ipc(&sock2, &["config", "--get", "mode.service.binding.esc"])
            .await
            .stdout,
        "reload-config; mode main"
    );
    // Verify auto-discovered config is actively watched when `auto-reload-config = true`!
    let dot_tmp = home.join(".aerogrid.toml.new");
    assert!(
        std::fs::write(
            &dot_tmp,
            "config-version = 2\nauto-reload-config = true\npersistent-workspaces = ['1', 'dev', 'ops', 'auto']\n[mode.main.binding]\nalt-h = 'focus left'\n",
        )
        .is_ok()
    );
    assert!(std::fs::rename(&dot_tmp, &dotfile).is_ok());
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_auto = false;
    while Instant::now() < deadline {
        if ipc(&sock2, &["list-workspaces", "--all"])
            .await
            .stdout
            .contains("auto")
        {
            saw_auto = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        saw_auto,
        "auto-discovered ~/.aerogrid.toml must be watched when auto-reload-config = true"
    );
    drop(g2);

    // Case 3: Both `$HOME/.aerogrid.toml` and `$XDG_CONFIG_HOME/aerogrid/aerogrid.toml` exist -> fatal exit 2!
    assert!(std::fs::write(&xdg_cfg, "config-version = 2\n").is_ok());
    let sock3 = tmp.path().join("run3").join("s.sock");
    let wal3 = tmp.path().join("wal3").join("recovery.json");
    let ambig = Command::new(bin)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg)
        .args([
            "--mock-backend",
            "--socket",
            sock3.to_str().unwrap_or_default(),
            "--wal-path",
            wal3.to_str().unwrap_or_default(),
        ])
        .output()
        .unwrap_or_else(|e| panic!("spawn case 3 failed: {e}"));
    assert_eq!(ambig.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&ambig.stderr);
    assert!(
        stderr.contains("Ambiguous config error")
            && stderr.contains(".aerogrid.toml")
            && stderr.contains("aerogrid.toml"),
        "expected ambiguity diagnostic listing both files, got: {stderr}"
    );
}

#[cfg(unix)]
fn run_recover_only_cmd(
    bin: &std::path::Path,
    wal_path: &std::path::Path,
    sock_path: &std::path::Path,
    status_path: &std::path::Path,
    extra_args: &[&str],
) -> (Option<i32>, aero_ipc::RecoveryStatusReport) {
    use aero_ipc::unix_sec::read_private_file_0600_bounded;
    use aero_ipc::{MAX_RECOVERY_STATUS_BYTES, RecoveryStatusReport};

    // Exercise WAL recovery, never the host compositor's D-Bus recovery path.
    let out = Command::new(bin)
        .env("AEROGRID_BACKEND", "mock")
        .arg("--recover-only")
        .args(extra_args)
        .args([
            "--wal-path",
            wal_path.to_str().unwrap_or_default(),
            "--socket",
            sock_path.to_str().unwrap_or_default(),
            "--status-file",
            status_path.to_str().unwrap_or_default(),
        ])
        .output()
        .unwrap_or_else(|e| panic!("recover-only failed: {e}"));
    let bytes = read_private_file_0600_bounded(status_path, MAX_RECOVERY_STATUS_BYTES)
        .unwrap_or_else(|e| panic!("0600 status read failed: {e}"));
    let rep = RecoveryStatusReport::from_json_bytes(&bytes)
        .unwrap_or_else(|e| panic!("parse report failed: {e}"));
    (out.status.code(), rep)
}

#[cfg(unix)]
#[test]
fn aerogrid_daemon_recover_only_enforces_lock_authority_0600_status_and_watchdog_handoff() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use aero_daemon::{WAL_SCHEMA_VERSION, WalDocument, WalPayload};
    use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_aerogrid-daemon"));
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let state_dir = tmp.path().join("state");
    assert!(std::fs::create_dir_all(&state_dir).is_ok());
    assert!(std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).is_ok());

    let wal_path = state_dir.join("recovery.json");
    let sock_path = state_dir.join("s.sock");
    let status_path = state_dir.join("recover-status.json");

    // 1. Absent WAL -> exit 0 + `0600` status JSON with `ok: true`.
    let (code1, rep1) = run_recover_only_cmd(&bin, &wal_path, &sock_path, &status_path, &[]);
    assert_eq!(code1, Some(0));
    assert!(rep1.ok && rep1.exit_code == 0 && rep1.message.contains("no WAL found"));
    assert!(!rep1.message.contains(state_dir.to_string_lossy().as_ref()));

    // 2. Live daemon holding `s.lock` -> manual `--recover-only` refuses with exit 2 + `0600` error JSON (`C2`, `C5`)!
    let live_doc = WalDocument::seal(WalPayload {
        schema_version: WAL_SCHEMA_VERSION,
        daemon_pid: std::process::id(),
        os_boot_id: aero_daemon::current_os_boot_id(),
        wal_seq: 9,
        updated_at_ms: 1_000,
        monitors: Vec::new(),
        entries: Vec::new(),
    })
    .unwrap_or_else(|e| panic!("seal WAL failed: {e}"));
    assert!(std::fs::write(&wal_path, serde_json::to_vec(&live_doc).unwrap_or_default()).is_ok());
    let live_lock = match try_acquire_socket_lock(&sock_path) {
        Ok(SocketLockAttempt::Acquired(g)) => g,
        other => panic!("failed to hold test s.lock: {other:?}"),
    };
    let (code2, rep2) = run_recover_only_cmd(&bin, &wal_path, &sock_path, &status_path, &[]);
    assert_eq!(code2, Some(2));
    assert!(!rep2.ok && rep2.exit_code == 2 && rep2.message.contains("s.lock"));

    // 3. Watchdog holding `s.lock` + `--watchdog-holds-lock` even while `daemon_pid` is still a
    //    zombie / exiting PID (`std::process::id()`) -> SUCCEEDS cleanly (`C2` fix)!
    let (code_wd, rep_wd) = run_recover_only_cmd(
        &bin,
        &wal_path,
        &sock_path,
        &status_path,
        &["--watchdog-holds-lock"],
    );
    assert_eq!(code_wd, Some(0));
    assert!(rep_wd.ok && rep_wd.exit_code == 0);
    drop(live_lock);

    // 4. Stale boot ID -> STILL discarded safely even under `--watchdog-holds-lock` (Guard 1 always runs)!
    let stale_doc = WalDocument::seal(WalPayload {
        schema_version: WAL_SCHEMA_VERSION,
        daemon_pid: 999_999,
        os_boot_id: "prior-boot-uuid-0000".to_owned(),
        wal_seq: 10,
        updated_at_ms: 1_000,
        monitors: Vec::new(),
        entries: Vec::new(),
    })
    .unwrap_or_else(|e| panic!("seal stale WAL failed: {e}"));
    assert!(
        std::fs::write(
            &wal_path,
            serde_json::to_vec(&stale_doc).unwrap_or_default()
        )
        .is_ok()
    );
    let (code3, rep3) = run_recover_only_cmd(
        &bin,
        &wal_path,
        &sock_path,
        &status_path,
        &["--watchdog-holds-lock"],
    );
    assert_eq!(code3, Some(0));
    assert!(rep3.ok && rep3.exit_code == 0 && rep3.message.contains("discarded stale WAL"));
    assert!(!wal_path.exists());
}

#[cfg(unix)]
#[test]
fn aerogrid_daemon_watchdog_and_cli_recover_windows_handoff_end_to_end() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Stdio;

    use aero_daemon::{WAL_SCHEMA_VERSION, WalDocument, WalPayload};

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_aerogrid-daemon"));
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let state_dir = tmp.path().join("state");
    assert!(std::fs::create_dir_all(&state_dir).is_ok());
    assert!(std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).is_ok());
    let wal_path = state_dir.join("recovery.json");
    let sock_path = state_dir.join("s.sock");

    let live_doc = WalDocument::seal(WalPayload {
        schema_version: WAL_SCHEMA_VERSION,
        daemon_pid: std::process::id(),
        os_boot_id: aero_daemon::current_os_boot_id(),
        wal_seq: 11,
        updated_at_ms: 1_000,
        monitors: Vec::new(),
        entries: Vec::new(),
    })
    .unwrap_or_else(|e| panic!("seal WAL failed: {e}"));

    // 1. Real sibling `aerogrid-watchdog` <-> real `aerogrid-daemon` crash-recovery handoff (`C2`, `M6`):
    //    Write WAL with live `daemon_pid == std::process::id()` (simulating macOS zombie / SMP race),
    //    drop watchdog stdin pipe -> real `aerogrid-watchdog` acquires `s.lock`, spawns sibling
    //    `aerogrid-daemon --recover-only --watchdog-holds-lock`, verifies & consumes WAL cleanly!
    let sibling_watchdog = bin.with_file_name("aerogrid-watchdog");
    if sibling_watchdog.is_file() {
        assert!(
            std::fs::write(&wal_path, serde_json::to_vec(&live_doc).unwrap_or_default()).is_ok()
        );
        let mut wd = Command::new(&sibling_watchdog)
            .env("AEROGRID_BACKEND", "mock")
            .args([
                "--socket",
                sock_path.to_str().unwrap_or_default(),
                "--wal-path",
                wal_path.to_str().unwrap_or_default(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn real watchdog failed: {e}"));
        drop(wd.stdin.take());
        assert_eq!(
            wd.wait()
                .unwrap_or_else(|e| panic!("wait real watchdog failed: {e}"))
                .code(),
            Some(0)
        );
        assert!(
            !wal_path.exists(),
            "real watchdog -> real aerogrid-daemon MUST recover & consume WAL even when daemon_pid is still exiting/zombie"
        );
    }

    // 2. Real sibling `aerogrid recover-windows` CLI end-to-end (`M6`):
    //    Verifies `0600` status-file roundtrip AND automatic temp status-file cleanup!
    let sibling_cli = bin.with_file_name("aerogrid");
    if sibling_cli.is_file() {
        verify_cli_recover_windows_handoff(&sibling_cli, tmp.path());
    }
}

#[cfg(unix)]
fn verify_cli_recover_windows_handoff(sibling_cli: &std::path::Path, tmp_root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Stdio;

    struct EmptyDirCleanupGuard {
        path: PathBuf,
        remove_on_drop: bool,
    }
    impl Drop for EmptyDirCleanupGuard {
        fn drop(&mut self) {
            if self.remove_on_drop {
                let _ = std::fs::remove_dir(&self.path);
            }
        }
    }

    #[cfg(target_os = "macos")]
    if std::path::Path::new("/Applications/AeroGrid.app/Contents/Info.plist").is_file() {
        eprintln!(
            "NOTE: skipping CLI `aerogrid recover-windows` smoke sub-check because \
             /Applications/AeroGrid.app is installed (would launch installed app via \
             LaunchServices against the real user WAL)"
        );
        return;
    }

    let cli_home = tmp_root.join("cli-home");
    let cli_state = cli_home.join(".local").join("state");
    assert!(std::fs::create_dir_all(&cli_state).is_ok());
    assert!(std::fs::set_permissions(&cli_state, std::fs::Permissions::from_mode(0o700)).is_ok());

    let mut cmd = Command::new(sibling_cli);
    cmd.env("HOME", &cli_home)
        .env("AEROGRID_BACKEND", "mock")
        .env("XDG_STATE_HOME", &cli_state)
        .env_remove("AEROGRID_SOCKET");

    #[cfg(target_os = "macos")]
    let status_dir = {
        cmd.env_remove("XDG_RUNTIME_DIR");
        aero_ipc::unix_sec::resolve_private_state_dir()
            .unwrap_or_else(|e| panic!("resolve_private_state_dir failed: {e}"))
    };
    #[cfg(not(target_os = "macos"))]
    let status_dir = {
        // Set isolated `XDG_RUNTIME_DIR` on non-macOS so `resolve_private_state_dir()` never
        // falls through to a host `/run/user/$UID` directory on systemd Linux runners.
        let cli_runtime = cli_home.join("runtime");
        assert!(std::fs::create_dir_all(&cli_runtime).is_ok());
        assert!(
            std::fs::set_permissions(&cli_runtime, std::fs::Permissions::from_mode(0o700)).is_ok()
        );
        cmd.env("XDG_RUNTIME_DIR", &cli_runtime);
        cli_runtime.join("aerogrid")
    };

    let _cleanup_guard = EmptyDirCleanupGuard {
        path: status_dir.clone(),
        remove_on_drop: !status_dir.exists(),
    };

    let child = cmd
        .arg("recover-windows")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn real aerogrid recover-windows failed: {e}"));
    let child_pid = child.id();
    let cli_out = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("wait real aerogrid recover-windows failed: {e}"));
    assert_eq!(
        cli_out.status.code(),
        Some(0),
        "cli stderr: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_stdout = String::from_utf8_lossy(&cli_out.stdout);
    assert!(
        cli_stdout.contains("no WAL found"),
        "expected status report message via 0600 status file, got: {cli_stdout}"
    );
    // Verify CLI RAII guard cleaned up its temporary `recover-<pid>-*.json` status file!
    let pid_prefix = format!("recover-{child_pid}-");
    let read_entries = std::fs::read_dir(&status_dir).unwrap_or_else(|e| {
        panic!(
            "expected status directory '{}' to exist after CLI recovery: {e}",
            status_dir.display()
        )
    });
    let leftover: Vec<_> = read_entries
        .map(|entry| {
            entry.unwrap_or_else(|e| {
                panic!("failed reading status dir '{}': {e}", status_dir.display())
            })
        })
        .filter(|e| e.file_name().to_string_lossy().starts_with(&pid_prefix))
        .collect();
    assert_eq!(
        leftover.len(),
        0,
        "CLI must remove temporary status file after reading: {leftover:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[allow(clippy::too_many_lines)]
fn aerogrid_daemon_wayland_cli_install_bridge_autodetect_and_fifo_sink_on_tokio() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Instant;

    use aero_config::{ParseOptions, TargetProfile, parse_config_str};
    use aero_daemon::{
        BrainConfig, DaemonHandle, DiskWalWriter, FifoPlatformEventSink, HeadlessMockBackend,
        PlanCoordinator, PlanCoordinatorConfig,
    };
    use aero_ipc::subscribe::SubscriberHub;
    use aero_ipc::unix_sec::{SocketLockAttempt, try_acquire_socket_lock};
    use aero_platform::{
        BackendCapabilities, CoordSpace, MonitorInfo, PlatformEvent, Rect, SimInstant,
    };

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_aerogrid-daemon"));
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let data_home = tmp.path().join("share");
    assert!(std::fs::create_dir_all(&data_home).is_ok());

    // 1. `--install-bridge gnome --dry-run --resolve-conflicts` exits 0 without touching disk!
    let dry = Command::new(&bin)
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .args([
            "--install-bridge",
            "gnome",
            "--dry-run",
            "--resolve-conflicts",
        ])
        .output()
        .unwrap_or_else(|e| panic!("install-bridge dry-run: {e}"));
    assert_eq!(dry.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&dry.stdout).contains("dry-run"));
    assert!(!data_home.join("gnome-shell").exists());

    // 2. `--backend auto` with `WAYLAND_DISPLAY` and no GNOME/KDE bus exits `2` with actionable error!
    let wl_err = Command::new(&bin)
        .env("WAYLAND_DISPLAY", "wayland-0")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/aero-test-bus",
        )
        .env_remove("DISPLAY")
        .args(["--backend", "auto"])
        .output()
        .unwrap_or_else(|e| panic!("auto wayland detect: {e}"));
    assert_eq!(wl_err.status.code(), Some(2));
    let wl_stderr = String::from_utf8_lossy(&wl_err.stderr);
    assert!(
        wl_stderr.contains("Sway") || wl_stderr.contains("Wayland"),
        "expected unsupported Wayland compositor guidance, got: {wl_stderr}"
    );

    // 3. `--recover-only --backend gnome` enforces Guard 2 (`s.lock`) even with absent `recovery.json`!
    let state_dir = tmp.path().join("wl-state");
    assert!(std::fs::create_dir_all(&state_dir).is_ok());
    assert!(std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).is_ok());
    let sock_path = state_dir.join("s.sock");
    let wal_path = state_dir.join("recovery.json");
    let status_path = state_dir.join("status.json");
    let live_lock = match try_acquire_socket_lock(&sock_path) {
        Ok(SocketLockAttempt::Acquired(g)) => g,
        other => panic!("lock failed: {other:?}"),
    };
    let (code_rec, rep_rec) = run_recover_only_cmd(
        &bin,
        &wal_path,
        &sock_path,
        &status_path,
        &["--backend", "gnome"],
    );
    assert_eq!(code_rec, Some(2));
    assert!(!rep_rec.ok && rep_rec.message.contains("s.lock"));
    drop(live_lock);

    // 4. Regression test for `R2-C1`: pushing causal `PlatformEvent`s via `FifoPlatformEventSink`
    //    directly from inside a multi-threaded Tokio worker MUST NEVER panic (`blocking_send`)!
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("tokio rt: {e}"));
    rt.block_on(async {
        let sink = FifoPlatformEventSink::new();
        let backend = Arc::new(HeadlessMockBackend::new(
            BackendCapabilities::ASYNC_CONFIGURE,
        ));
        let wal = Arc::new(DiskWalWriter::new(tmp.path().join("rt-wal.json")));
        let coordinator = Arc::new(PlanCoordinator::new(
            backend.clone(),
            wal,
            PlanCoordinatorConfig::default(),
        ));
        let parsed = parse_config_str(
            "config-version = 2\n",
            &ParseOptions {
                active_profile: TargetProfile::LinuxGnome,
                ..ParseOptions::default()
            },
        );
        let mon = MonitorInfo {
            id: "m0".to_owned(),
            name: "eDP-1".to_owned(),
            is_primary: true,
            rect: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1080),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            appkit_screen_index: None,
            tiling_height_inset: 0,
        };
        let handle = DaemonHandle::spawn_with_clock_origin_and_options(
            BrainConfig {
                profile: TargetProfile::LinuxGnome,
                config: parsed.active_config().clone(),
                explicit_config_path: None,
                config_path: None,
                initial_config_hash: None,
                monitors: vec![mon.clone()],
                read_only: false,
                server_version_and_hash: "test".to_owned(),
                sync_plan_execution: false,
            },
            backend,
            coordinator,
            SubscriberHub::new(),
            Instant::now(),
            true,
        );
        let h_shut = handle.clone();
        sink.attach(
            handle.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(move || h_shut.request_shutdown()),
        )
        .await;

        // Push causal `BridgeReconnected` directly from a spawned Tokio worker task!
        let sink_task = Arc::clone(&sink);
        tokio::spawn(async move {
            sink_task.push(PlatformEvent::BridgeReconnected {
                gnome: None,
                monitors: vec![mon],
                live_windows: Vec::new(),
                minimize_ownership_known: true,
                at: SimInstant(10),
            });
        })
        .await
        .unwrap_or_else(|e| panic!("Tokio worker panicked pushing causal event: {e}"));

        handle.stop_actor_without_restore().await;
    });
}
