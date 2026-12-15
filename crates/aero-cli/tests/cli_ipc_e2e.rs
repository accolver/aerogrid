#![forbid(unsafe_code)]

//! Real `aerospace` CLI binary <-> real loopback UDS `IpcServer` end-to-end integration tests
//! (`TDD.md §5.1–§5.2`; `AGENTS.md §2.4` — exercises the real compiled binary over OS sockets).

#![cfg(unix)]

use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::Arc;

use aero_cli_args::ServerEventType;
use aero_ipc::server::{IpcServer, IpcServerConfig, IpcServiceHandler};
use aero_ipc::subscribe::SubscriberHub;
use aero_ipc::{ClientRequest, ServerAnswer, ServerEvent};
use tokio::sync::watch;

struct CliTestService;

impl IpcServiceHandler for CliTestService {
    fn handle_rpc<'a>(
        &'a self,
        request: ClientRequest,
        _negotiated_version: u32,
        read_only: bool,
    ) -> Pin<Box<dyn Future<Output = ServerAnswer> + Send + 'a>> {
        Box::pin(async move {
            if read_only && request.args.first().map(String::as_str) == Some("list-exec-env-vars") {
                return ServerAnswer::fail(
                    "Command 'list-exec-env-vars' is forbidden in --read-only mode",
                    "0.1.0-e2e",
                );
            }
            if request.args.first().map(String::as_str) == Some("test") {
                return ServerAnswer {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: String::new(),
                    server_version_and_hash: "0.1.0-e2e".to_owned(),
                    data: None,
                };
            }
            let summary = format!(
                "args={}|stdin={}|wid={:?}|ws={:?}",
                request.args.join(" "),
                request.stdin.trim(),
                request.window_id.into_option(),
                request.workspace.into_option(),
            );
            ServerAnswer::ok(summary, "0.1.0-e2e")
        })
    }

    fn initial_subscribe_events<'a>(
        &'a self,
        _events: &'a [ServerEventType],
    ) -> Pin<Box<dyn Future<Output = Vec<ServerEvent>> + Send + 'a>> {
        Box::pin(async {
            vec![ServerEvent::FocusedWorkspaceChanged {
                workspace: "main".to_owned(),
                prev_workspace: "main".to_owned(),
            }]
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_binary_roundtrips_over_uds_with_token_env_vars_and_exit_codes() {
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_path = tmp.path().join("cli-e2e").join("s.sock");
    let hub = SubscriberHub::new();
    let mut cfg = IpcServerConfig::new(sock_path.clone(), "0.1.0-e2e");
    cfg.require_session_token = true;
    cfg.read_only = true;

    let Ok(server) = IpcServer::bind(cfg, hub) else {
        panic!("IpcServer::bind failed");
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let join = tokio::spawn(async move {
        let _ = server.serve(Arc::new(CliTestService), shutdown_rx).await;
    });

    let bin = env!("CARGO_BIN_EXE_aerospace");

    // 1. Valid CLI command with AEROSPACE_SOCKET + AEROSPACE_WINDOW_ID + AEROSPACE_WORKSPACE
    //    auto-loads sibling `session.token` and receives exit 0 + stdout!
    let sock_1 = sock_path.clone();
    let out1 = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args(["list-windows", "--all"])
            .env("AEROSPACE_SOCKET", &sock_1)
            .env("AEROSPACE_WINDOW_ID", "77")
            .env("AEROSPACE_WORKSPACE", "dev")
            .output()
    })
    .await;
    let Ok(Ok(o1)) = out1 else {
        panic!("CLI run failed: {out1:?}");
    };
    assert_eq!(o1.status.code(), Some(0));
    let stdout1 = String::from_utf8_lossy(&o1.stdout);
    assert!(stdout1.contains("args=list-windows --all"));
    assert!(stdout1.contains("wid=Some(77)"));
    assert!(stdout1.contains("ws=Some(\"dev\")"));

    // 2. Exit code `1` (`false` / `test` returning false) propagates faithfully!
    let sock_2 = sock_path.clone();
    let out2 = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args(["test", "%{workspace}", "=", "nope"])
            .env("AEROSPACE_SOCKET", &sock_2)
            .output()
    })
    .await;
    let Ok(Ok(o2)) = out2 else {
        panic!("CLI test run failed");
    };
    assert_eq!(o2.status.code(), Some(1));

    // 3. `--read-only` rejection returns exit code `2` with stderr message!
    let sock_3 = sock_path.clone();
    let out3 = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args(["list-exec-env-vars"])
            .env("AEROSPACE_SOCKET", &sock_3)
            .output()
    })
    .await;
    let Ok(Ok(o3)) = out3 else {
        panic!("CLI read-only run failed");
    };
    assert_eq!(o3.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o3.stderr).contains("forbidden in --read-only"));

    let _ = shutdown_tx.send(true);
    let _ = join.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_binary_enforces_piped_stdin_flag_and_forwards_stdin_over_uds() {
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_path = tmp.path().join("cli-stdin").join("s.sock");
    let hub = SubscriberHub::new();
    let Ok(server) = IpcServer::bind(IpcServerConfig::new(sock_path.clone(), "0.1.0-e2e"), hub)
    else {
        panic!("IpcServer::bind failed");
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let join = tokio::spawn(async move {
        let _ = server.serve(Arc::new(CliTestService), shutdown_rx).await;
    });
    let bin = env!("CARGO_BIN_EXE_aerospace");

    // Piped stdin without `--stdin` on `workspace next` MUST fail locally with exit `2`.
    let sock_4 = sock_path.clone();
    let out4 = tokio::task::spawn_blocking(move || {
        let Ok(mut child) = Command::new(bin)
            .args(["workspace", "next"])
            .env("AEROSPACE_SOCKET", &sock_4)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            panic!("spawn failed");
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"1\n2\n");
        }
        child.wait_with_output()
    })
    .await;
    let Ok(Ok(o4)) = out4 else {
        panic!("piped stdin fail test failed");
    };
    assert_eq!(o4.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o4.stderr).contains("--stdin"));

    // Explicit `--stdin` forwards piped lines over real UDS cleanly!
    let sock_5 = sock_path.clone();
    let out5 = tokio::task::spawn_blocking(move || {
        let Ok(mut child) = Command::new(bin)
            .args(["workspace", "--stdin", "next"])
            .env("AEROSPACE_SOCKET", &sock_5)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            panic!("spawn failed");
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"1\n2\n");
        }
        child.wait_with_output()
    })
    .await;
    let Ok(Ok(o5)) = out5 else {
        panic!("piped stdin ok test failed");
    };
    assert_eq!(o5.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&o5.stdout).contains("stdin=1\n2"));

    let _ = shutdown_tx.send(true);
    let _ = join.await;
}
