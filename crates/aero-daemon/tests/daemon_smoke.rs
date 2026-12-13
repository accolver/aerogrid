use std::process::Command;

#[test]
fn aerospaced_binary_handles_help_version_and_invalid_flags() {
    let bin = env!("CARGO_BIN_EXE_aerospaced");

    for flag in ["-h", "--help"] {
        let res = Command::new(bin).arg(flag).output();
        assert!(res.is_ok());
        if let Ok(out) = res {
            assert_eq!(out.status.code(), Some(0));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("aerospaced "));
        }
    }

    for flag in ["-v", "--version"] {
        let res = Command::new(bin).arg(flag).output();
        assert!(res.is_ok());
        if let Ok(out) = res {
            assert_eq!(out.status.code(), Some(0));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("aerospaced "));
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
async fn aerospaced_auto_discovers_default_config_and_rejects_ambiguous_configs() {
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
        panic!("mock aerospaced never became ready at {}", sock.display());
    }

    let bin = env!("CARGO_BIN_EXE_aerospaced");
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    assert!(std::fs::create_dir_all(xdg.join("aerospace")).is_ok());
    assert!(std::fs::create_dir_all(&home).is_ok());

    // Case 1: Start with NO user config (`DefaultEmbedded`), then dynamically create `~/.aerospace.toml`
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
    let default_ws = ipc(&sock1, &["list-workspaces", "--all"]).await;
    assert_eq!(default_ws.exit_code, 0);
    assert!(
        default_ws.stdout.lines().count() >= 20,
        "embedded default-config.toml should load default workspaces, got: {}",
        default_ws.stdout
    );

    // Create `~/.aerospace.toml` after startup and reload!
    let dotfile = home.join(".aerospace.toml");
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
    let xdg_cfg = xdg.join("aerospace").join("aerospace.toml");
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

    // Case 2: `$HOME/.aerospace.toml` exists at startup -> auto-discovered, watched, and queryable via dotted keys!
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
    let dot_tmp = home.join(".aerospace.toml.new");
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
        "auto-discovered ~/.aerospace.toml must be watched when auto-reload-config = true"
    );
    drop(g2);

    // Case 3: Both `$HOME/.aerospace.toml` and `$XDG_CONFIG_HOME/aerospace/aerospace.toml` exist -> fatal exit 2!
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
            && stderr.contains(".aerospace.toml")
            && stderr.contains("aerospace.toml"),
        "expected ambiguity diagnostic listing both files, got: {stderr}"
    );
}
