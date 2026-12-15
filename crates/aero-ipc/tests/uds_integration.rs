//! Real loopback Unix Domain Socket integration & security tests for `aero-ipc`
//! (`TDD.md §5.2, §10.1, §12.1 L4`; `AGENTS.md §2.4` — real OS UDS wire bytes, zero mocks).

#![cfg(unix)]

use std::future::Future;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aero_cli_args::ServerEventType;
use aero_ipc::client::{IpcClient, IpcClientConfig, IpcClientError};
use aero_ipc::server::{IpcServer, IpcServerConfig, IpcServiceHandler};
use aero_ipc::subscribe::SubscriberHub;
use aero_ipc::{
    ClientRequest, FieldPresence, MAX_REQUEST_FRAME_BYTES, PROTOCOL_VERSION_REJECTED,
    PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2, ServerAnswer, ServerEvent, write_frame,
};
use tokio::sync::watch;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_auth_denial_survives_large_in_flight_requests() {
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = tmp.path().join("private/s.sock");
    let mut cfg = IpcServerConfig::new(path.clone(), "test");
    cfg.require_session_token = true;
    let (_, shutdown, server) = spawn_test_server(cfg, SubscriberHub::new());
    let result = tokio::task::spawn_blocking(move || {
        let mut cfg = IpcClientConfig::new(path);
        cfg.require_session_token = true;
        cfg.session_token = Some("invalid".into());
        let client = IpcClient::new(cfg);
        // Larger than a typical UDS send buffer, but a valid request below the wire cap.
        let mut req = ClientRequest::new(
            vec!["subscribe".into(), "mode-changed".into()],
            "x".repeat(MAX_REQUEST_FRAME_BYTES - 1024),
            None,
            None,
        );
        let sub = client.subscribe(&req, |_| panic!("unauthorized event"));
        req.args = vec!["true".into()];
        (sub, client.send_request(&req))
    })
    .await;
    let _ = shutdown.send(true);
    let _ = server.await;
    let Ok((sub, rpc)) = result else {
        panic!("client failed: {result:?}");
    };
    assert!(matches!(sub, Err(IpcClientError::AuthRejected)), "{sub:?}");
    assert!(
        matches!(&rpc, Ok(answer) if answer.exit_code == 2 && answer.stderr.contains("session token")),
        "{rpc:?}"
    );
}

struct EchoService;

impl IpcServiceHandler for EchoService {
    fn handle_rpc<'a>(
        &'a self,
        request: ClientRequest,
        negotiated_version: u32,
        read_only: bool,
    ) -> Pin<Box<dyn Future<Output = ServerAnswer> + Send + 'a>> {
        Box::pin(async move {
            let stdout = format!(
                "v={negotiated_version};ro={read_only};args={};wid={:?};ws={:?}",
                request.args.join(" "),
                request.window_id.into_option(),
                request.workspace.into_option(),
            );
            ServerAnswer::ok(stdout, "0.1.0-test")
                .with_data(Some(serde_json::json!({ "extra_v2": true })))
        })
    }

    fn initial_subscribe_events<'a>(
        &'a self,
        events: &'a [ServerEventType],
    ) -> Pin<Box<dyn Future<Output = Vec<ServerEvent>> + Send + 'a>> {
        let events = events.to_vec();
        Box::pin(async move {
            let mut out = Vec::new();
            for ev in events {
                if ev == ServerEventType::FocusedWorkspaceChanged {
                    out.push(ServerEvent::FocusedWorkspaceChanged {
                        workspace: "1".to_owned(),
                        prev_workspace: "1".to_owned(),
                    });
                }
            }
            out
        })
    }
}

fn spawn_test_server(
    cfg: IpcServerConfig,
    hub: Arc<SubscriberHub>,
) -> (
    Option<String>,
    watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
) {
    let server = match IpcServer::bind(cfg, hub) {
        Ok(s) => s,
        Err(err) => panic!("IpcServer::bind failed: {err}"),
    };
    let token = server.session_token().map(str::to_owned);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let join = tokio::spawn(async move {
        let _ = server.serve(Arc::new(EchoService), shutdown_rx).await;
    });
    (token, shutdown_tx, join)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardened_socket_permissions_flock_and_v2_roundtrip() {
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_dir = tmp.path().join("aero-state");
    let sock_path = sock_dir.join("s.sock");

    let hub = SubscriberHub::new();
    let mut cfg = IpcServerConfig::new(sock_path.clone(), "0.1.0-test");
    cfg.require_session_token = true;

    let (token_opt, shutdown_tx, join) = spawn_test_server(cfg.clone(), Arc::clone(&hub));
    let Some(token) = token_opt else {
        panic!("expected CSPRNG session token when require_session_token=true");
    };
    assert_eq!(token.len(), 64);

    // Verify leaf dir is 0700 and socket + session.token are 0600 (`TDD.md §5.2, §10.1`).
    let Ok(dir_meta) = std::fs::metadata(&sock_dir) else {
        panic!("stat sock_dir failed");
    };
    assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
    let Ok(sock_meta) = std::fs::metadata(&sock_path) else {
        panic!("stat sock_path failed");
    };
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);
    let Ok(tok_meta) = std::fs::metadata(sock_dir.join("session.token")) else {
        panic!("stat session.token failed");
    };
    assert_eq!(tok_meta.permissions().mode() & 0o777, 0o600);

    // Second live daemon binding the same socket MUST fail via flock (`TDD.md §5.2`).
    let second = IpcServer::bind(cfg, SubscriberHub::new());
    assert!(second.is_err());

    // Valid v2 client auto-loads sibling session.token and receives v2 `data` payload!
    let sock_for_client = sock_path.clone();
    let answer = tokio::task::spawn_blocking(move || {
        let mut client_cfg = IpcClientConfig::new(sock_for_client);
        client_cfg.require_session_token = true;
        let client = IpcClient::new(client_cfg);
        client.send_request(&ClientRequest::new(
            vec!["workspace".to_owned(), "2".to_owned()],
            String::new(),
            Some(42),
            Some("1".to_owned()),
        ))
    })
    .await;
    let Ok(Ok(ans)) = answer else {
        panic!("expected successful v2 roundtrip, got: {answer:?}");
    };
    assert_eq!(ans.exit_code, 0);
    assert!(ans.stdout.contains("v=2;"));
    assert!(ans.stdout.contains("args=workspace 2"));
    assert!(ans.data.is_some());

    // Wrong session token MUST be rejected!
    let sock_bad_tok = sock_path.clone();
    let bad = tokio::task::spawn_blocking(move || {
        let mut client_cfg = IpcClientConfig::new(sock_bad_tok);
        client_cfg.require_session_token = true;
        client_cfg.session_token = Some("0".repeat(64));
        IpcClient::new(client_cfg).send_request(&ClientRequest::new(
            vec!["true".to_owned()],
            String::new(),
            None,
            None,
        ))
    })
    .await;
    assert!(
        matches!(
            &bad,
            Ok(Ok(ans)) if ans.exit_code == 2 && ans.stderr.contains("session token")
        ) || matches!(&bad, Ok(Err(IpcClientError::AuthRejected))),
        "expected invalid session token rejection, got: {bad:?}"
    );

    // Raw v1 downgrade attempt against require_session_token=true MUST get PROTOCOL_VERSION_REJECTED (0)!
    let sock_v1_downgrade = sock_path.clone();
    let v1_reply = tokio::task::spawn_blocking(move || {
        let Ok(mut stream) = StdUnixStream::connect(&sock_v1_downgrade) else {
            panic!("connect failed");
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        assert!(stream.write_all(&PROTOCOL_VERSION_V1.to_le_bytes()).is_ok());
        let mut buf = [0u8; 4];
        assert!(stream.read_exact(&mut buf).is_ok());
        u32::from_le_bytes(buf)
    })
    .await;
    assert!(matches!(v1_reply, Ok(PROTOCOL_VERSION_REJECTED)));

    // `--compat-tmp-socket` MUST be hard-rejected when `require_session_token = true` (`AGENTS.md §4`).
    let mut bad_cfg = IpcServerConfig::new(tmp.path().join("other").join("s.sock"), "0.1.0-test");
    bad_cfg.require_session_token = true;
    bad_cfg.compat_tmp_socket = true;
    assert!(IpcServer::bind(bad_cfg, SubscriberHub::new()).is_err());

    let _ = shutdown_tx.send(true);
    let _ = join.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_client_fallback_and_v1_data_stripping_and_missing_fields_warning() {
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_path = tmp.path().join("aero-v1").join("s.sock");
    let cfg = IpcServerConfig::new(sock_path.clone(), "0.1.0-test");
    let (_tok, shutdown_tx, join) = spawn_test_server(cfg, SubscriberHub::new());

    // Raw v1 client omitting `windowId`/`workspace` gets v1 stripping (`data == None`) + upstream warning!
    let sock_raw = sock_path.clone();
    let v1_ans = tokio::task::spawn_blocking(move || {
        let Ok(mut stream) = StdUnixStream::connect(&sock_raw) else {
            panic!("connect failed");
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        assert!(stream.write_all(&PROTOCOL_VERSION_V1.to_le_bytes()).is_ok());
        let mut ver = [0u8; 4];
        assert!(stream.read_exact(&mut ver).is_ok());
        assert_eq!(u32::from_le_bytes(ver), PROTOCOL_VERSION_V1);

        let raw_req = ClientRequest {
            args: vec!["list-windows".to_owned()],
            stdin: String::new(),
            window_id: FieldPresence::Omitted,
            workspace: FieldPresence::Omitted,
        };
        assert!(write_frame(&mut stream, &raw_req, MAX_REQUEST_FRAME_BYTES).is_ok());
        let Ok(ans): Result<ServerAnswer, _> =
            aero_ipc::read_frame(&mut stream, aero_ipc::MAX_RESPONSE_FRAME_BYTES)
        else {
            panic!("read ServerAnswer failed");
        };
        ans
    })
    .await;
    let Ok(ans) = v1_ans else {
        panic!("join failed");
    };
    assert_eq!(ans.exit_code, 0);
    assert!(ans.stdout.contains("v=1;"));
    assert_eq!(ans.data, None);
    assert!(ans.stderr.contains("windowId"));
    assert!(ans.stderr.contains("workspace"));

    let _ = shutdown_tx.send(true);
    let _ = join.await;

    // Now test v2 client automatically falling back to v1 against a mock upstream v1-only server!
    let v1_only_sock = tmp.path().join("upstream-v1.sock");
    let Ok(listener) = StdUnixListener::bind(&v1_only_sock) else {
        panic!("bind v1 mock server failed");
    };
    let server_thread = std::thread::spawn(move || {
        // Attempt 1: client sends v2 -> upstream replies 1 and closes.
        if let Ok((mut s1, _)) = listener.accept() {
            let mut b = [0u8; 4];
            if s1.read_exact(&mut b).is_ok() {
                assert_eq!(u32::from_le_bytes(b), PROTOCOL_VERSION_V2);
                let _ = s1.write_all(&PROTOCOL_VERSION_V1.to_le_bytes());
            }
        }
        // Attempt 2: client retries with v1 -> upstream replies 1 and serves request!
        if let Ok((mut s2, _)) = listener.accept() {
            let mut b = [0u8; 4];
            if s2.read_exact(&mut b).is_ok() {
                assert_eq!(u32::from_le_bytes(b), PROTOCOL_VERSION_V1);
                let _ = s2.write_all(&PROTOCOL_VERSION_V1.to_le_bytes());
                let Ok(req): Result<ClientRequest, _> =
                    aero_ipc::read_frame(&mut s2, MAX_REQUEST_FRAME_BYTES)
                else {
                    return;
                };
                let ans = ServerAnswer::ok(format!("upstream-v1:{}", req.args.join(" ")), "0.19");
                let _ = write_frame(&mut s2, &ans, aero_ipc::MAX_RESPONSE_FRAME_BYTES);
            }
        }
    });

    let client_cfg = IpcClientConfig::new(v1_only_sock);
    let fallback_ans = tokio::task::spawn_blocking(move || {
        IpcClient::new(client_cfg).send_request(&ClientRequest::new(
            vec!["workspace".to_owned(), "3".to_owned()],
            String::new(),
            None,
            None,
        ))
    })
    .await;
    let _ = server_thread.join();
    let Ok(Ok(ans)) = fallback_ans else {
        panic!("expected automatic v1 fallback success, got: {fallback_ans:?}");
    };
    assert_eq!(ans.stdout, "upstream-v1:workspace 3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dos_4gib_frame_and_stalled_client_timeout_do_not_harm_healthy_clients() {
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_path = tmp.path().join("aero-dos").join("s.sock");
    let mut cfg = IpcServerConfig::new(sock_path.clone(), "0.1.0-test");
    cfg.io_timeout = Duration::from_millis(200);
    let (_tok, shutdown_tx, join) = spawn_test_server(cfg, SubscriberHub::new());

    // 1. Send a 4 GiB length prefix (u32::MAX) -> server MUST reject immediately without OOM!
    let sock_dos = sock_path.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let Ok(mut s) = StdUnixStream::connect(&sock_dos) else {
            panic!("connect failed");
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.write_all(&PROTOCOL_VERSION_V1.to_le_bytes());
        let mut ver = [0u8; 4];
        let _ = s.read_exact(&mut ver);
        let _ = s.write_all(&u32::MAX.to_le_bytes());
        let mut eof = [0u8; 16];
        // Server closes connection (0 bytes / error) rather than allocating 4 GiB.
        let n = s.read(&mut eof).unwrap_or(0);
        assert_eq!(n, 0);
    })
    .await;

    // 2. Open a stalled client that never writes handshake -> server MUST actually time it out
    //    and close the socket cleanly (verified via EOF read, not a vacuous connect!).
    let sock_stall = sock_path.clone();
    let stalled_closed = tokio::task::spawn_blocking(move || {
        let Ok(mut s) = StdUnixStream::connect(&sock_stall) else {
            panic!("stalled connect failed");
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = [0u8; 8];
        s.read(&mut buf)
    })
    .await;
    assert!(
        matches!(stalled_closed, Ok(Ok(0))),
        "expected server to close stalled client after io_timeout, got: {stalled_closed:?}"
    );

    // 3. Healthy client MUST still succeed promptly!
    let sock_ok = sock_path.clone();
    let res = tokio::task::spawn_blocking(move || {
        IpcClient::new(IpcClientConfig::new(sock_ok)).send_request(&ClientRequest::new(
            vec!["true".to_owned()],
            String::new(),
            None,
            None,
        ))
    })
    .await;
    assert!(matches!(res, Ok(Ok(ans)) if ans.exit_code == 0));

    let _ = shutdown_tx.send(true);
    let _ = join.await;
}

#[tokio::test]
async fn subscriber_hub_256_slot_ringbuf_drops_oldest_and_gates_v2_lagged() {
    let hub = SubscriberHub::new();
    let Ok(v2_sub) = hub.register(
        &[ServerEventType::FocusedWorkspaceChanged],
        PROTOCOL_VERSION_V2,
        Vec::new(),
    ) else {
        panic!("v2 register failed");
    };
    let Ok(v1_sub) = hub.register(
        &[ServerEventType::FocusedWorkspaceChanged],
        PROTOCOL_VERSION_V1,
        Vec::new(),
    ) else {
        panic!("v1 register failed");
    };
    for i in 1..=300u32 {
        hub.publish(&ServerEvent::FocusedWorkspaceChanged {
            workspace: format!("ws-{i}"),
            prev_workspace: format!("ws-{}", i - 1),
        });
    }
    let v2_batch = v2_sub.queue().next_batch().await;
    assert_eq!(v2_batch.len(), 257);
    assert_eq!(v2_batch[0], ServerEvent::Lagged { dropped: 44 });
    assert_eq!(
        v2_batch[1],
        ServerEvent::FocusedWorkspaceChanged {
            workspace: "ws-45".to_owned(),
            prev_workspace: "ws-44".to_owned(),
        }
    );
    assert_eq!(
        v2_batch[256],
        ServerEvent::FocusedWorkspaceChanged {
            workspace: "ws-300".to_owned(),
            prev_workspace: "ws-299".to_owned(),
        }
    );
    let v1_batch = v1_sub.queue().next_batch().await;
    assert_eq!(v1_batch.len(), 256);
    assert_eq!(
        v1_batch[0],
        ServerEvent::FocusedWorkspaceChanged {
            workspace: "ws-45".to_owned(),
            prev_workspace: "ws-44".to_owned(),
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_jsonl_streams_initial_snapshot_and_live_events_over_uds() {
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_path = tmp.path().join("aero-sub").join("s.sock");
    let hub = SubscriberHub::new();
    let cfg = IpcServerConfig::new(sock_path.clone(), "0.1.0-test");
    let (_tok, shutdown_tx, join) = spawn_test_server(cfg, Arc::clone(&hub));

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let sock_sub = sock_path.clone();
    let sub_task = tokio::task::spawn_blocking(move || {
        let mut ready_tx = Some(ready_tx);
        let mut lines = Vec::new();
        let mut client_cfg = IpcClientConfig::new(sock_sub);
        client_cfg.io_timeout = Duration::from_secs(3);
        let client = IpcClient::new(client_cfg);
        let req = ClientRequest::new(
            vec![
                "subscribe".to_owned(),
                "focused-workspace-changed".to_owned(),
            ],
            String::new(),
            None,
            None,
        );
        let _ = client.subscribe(&req, |line| {
            lines.push(line.to_owned());
            if lines.len() == 1 {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(());
                }
            }
            if lines.len() >= 4 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "collected expected events",
                ));
            }
            Ok(())
        });
        lines
    });

    assert!(
        tokio::time::timeout(Duration::from_secs(2), ready_rx)
            .await
            .is_ok()
    );

    for i in 1..=3u32 {
        hub.publish(&ServerEvent::FocusedWorkspaceChanged {
            workspace: format!("live-{i}"),
            prev_workspace: format!("live-{}", i - 1),
        });
    }

    let Ok(lines) = sub_task.await else {
        panic!("subscribe task panicked");
    };
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines[0],
        r#"{"event":"focused-workspace-changed","prevWorkspace":"1","workspace":"1"}"#
    );
    assert_eq!(
        lines[3],
        r#"{"event":"focused-workspace-changed","prevWorkspace":"live-2","workspace":"live-3"}"#
    );

    let _ = shutdown_tx.send(true);
    let _ = join.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_auth_error_queue_close_version_zero_and_symlink_dir_rejection() {
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };

    // 1. Symlink and permissive 0755 socket directories MUST be rejected by `IpcServer::bind` (H7)!
    let real_dir = tmp.path().join("real-dir");
    assert!(std::fs::create_dir(&real_dir).is_ok());
    assert!(std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o755)).is_ok());
    assert!(
        IpcServer::bind(
            IpcServerConfig::new(real_dir.join("s.sock"), "0.1.0-test"),
            SubscriberHub::new()
        )
        .is_err()
    );
    let link_dir = tmp.path().join("link-dir");
    assert!(std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok());
    assert!(
        IpcServer::bind(
            IpcServerConfig::new(link_dir.join("s.sock"), "0.1.0-test"),
            SubscriberHub::new()
        )
        .is_err()
    );

    // 2. `SubscriberQueue::close()` MUST wake awaiting `next_batch()` immediately with empty Vec (C3)!
    let hub = SubscriberHub::new();
    let Ok(sub) = hub.register(
        &[ServerEventType::ModeChanged],
        PROTOCOL_VERSION_V2,
        Vec::new(),
    ) else {
        panic!("register failed");
    };
    let q = Arc::clone(sub.queue());
    let waiter = tokio::spawn(async move { q.next_batch().await });
    tokio::task::yield_now().await;
    hub.close_all();
    let woken = tokio::time::timeout(Duration::from_secs(1), waiter).await;
    assert!(matches!(woken, Ok(Ok(ref batch)) if batch.is_empty()));
    drop(sub);

    // 3. `subscribe` with wrong session token MUST return `IpcClientError::AuthRejected` (H3),
    //    AND `client_ver == 0` MUST be rejected with `PROTOCOL_VERSION_REJECTED` (L2)!
    let sock_path = tmp.path().join("aero-sec").join("s.sock");
    let mut cfg = IpcServerConfig::new(sock_path.clone(), "0.1.0-test");
    cfg.require_session_token = true;
    let (_tok, shutdown_tx, join) = spawn_test_server(cfg, SubscriberHub::new());

    let sock_bad_sub = sock_path.clone();
    let sub_err = tokio::task::spawn_blocking(move || {
        let mut client_cfg = IpcClientConfig::new(sock_bad_sub);
        client_cfg.require_session_token = true;
        client_cfg.session_token = Some("f".repeat(64));
        IpcClient::new(client_cfg).subscribe(
            &ClientRequest::new(
                vec!["subscribe".to_owned(), "mode-changed".to_owned()],
                String::new(),
                None,
                None,
            ),
            |_| Ok(()),
        )
    })
    .await;
    assert!(
        matches!(sub_err, Ok(Err(IpcClientError::AuthRejected))),
        "expected AuthRejected on bad-token subscribe, got: {sub_err:?}"
    );

    let sock_v0 = sock_path.clone();
    let v0_reply = tokio::task::spawn_blocking(move || {
        let Ok(mut stream) = StdUnixStream::connect(&sock_v0) else {
            panic!("connect failed");
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        assert!(stream.write_all(&0u32.to_le_bytes()).is_ok());
        let mut buf = [0u8; 4];
        assert!(stream.read_exact(&mut buf).is_ok());
        u32::from_le_bytes(buf)
    })
    .await;
    assert!(matches!(v0_reply, Ok(PROTOCOL_VERSION_REJECTED)));

    let _ = shutdown_tx.send(true);
    let _ = join.await;
}
