#![cfg(windows)]

//! Real loopback Windows Named Pipe integration tests (`TDD.md §5.2`, `AGENTS.md §4`).

use std::future::Future;
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aero_cli_args::{ParsedCmd, ServerEventType, parse_cmd_args};
use aero_ipc::client::{IpcClient, IpcClientConfig, IpcClientError};
use aero_ipc::server::IpcServiceHandler;
use aero_ipc::subscribe::SubscriberHub;
use aero_ipc::win_server::{IpcServer, IpcServerConfig};
use aero_ipc::{
    ClientRequest, ConnectionMode, MAX_AUTH_FRAME_BYTES, MAX_REQUEST_FRAME_BYTES,
    PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2, ServerAnswer, ServerEvent, V2AuthFrame, write_frame,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

static PIPE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_pipe_path(label: &str) -> PathBuf {
    let n = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    PathBuf::from(format!(r"\\.\pipe\aerogrid-test-{label}-{pid}-{n}"))
}

struct EchoHandler;

impl IpcServiceHandler for EchoHandler {
    fn handle_rpc<'a>(
        &'a self,
        request: ClientRequest,
        negotiated_version: u32,
        _read_only: bool,
    ) -> Pin<Box<dyn Future<Output = ServerAnswer> + Send + 'a>> {
        Box::pin(async move {
            let reply = format!("v{negotiated_version}:{}", request.args.join(" "));
            ServerAnswer::ok(reply, "0.1.0 test")
                .with_data(Some(serde_json::json!({ "echo": request.args })))
        })
    }

    fn initial_subscribe_events<'a>(
        &'a self,
        _events: &'a [ServerEventType],
    ) -> Pin<Box<dyn Future<Output = Vec<ServerEvent>> + Send + 'a>> {
        Box::pin(async move {
            vec![ServerEvent::FocusChanged {
                window_id: Some(7),
                workspace: "1".to_owned(),
            }]
        })
    }
}

struct ReadOnlyGatingHandler;

impl IpcServiceHandler for ReadOnlyGatingHandler {
    fn handle_rpc<'a>(
        &'a self,
        request: ClientRequest,
        negotiated_version: u32,
        read_only: bool,
    ) -> Pin<Box<dyn Future<Output = ServerAnswer> + Send + 'a>> {
        Box::pin(async move {
            match parse_cmd_args(&request.args) {
                ParsedCmd::Cmd(cmd) => {
                    let cmd_name = request.args.first().map_or("", String::as_str);
                    if read_only && !cmd.kind().is_allowed_in_read_only() {
                        return ServerAnswer::fail(
                            format!("ERROR: command '{cmd_name}' is forbidden in --read-only mode"),
                            "0.1.0 test",
                        );
                    }
                    ServerAnswer::ok(
                        format!("v{negotiated_version}:ro={read_only}:{cmd_name}"),
                        "0.1.0 test",
                    )
                }
                ParsedCmd::Failure { msg, .. } => ServerAnswer::fail(msg, "0.1.0 test"),
                ParsedCmd::Help(help) => ServerAnswer::ok(help, "0.1.0 test"),
            }
        })
    }

    fn initial_subscribe_events<'a>(
        &'a self,
        _events: &'a [ServerEventType],
    ) -> Pin<Box<dyn Future<Output = Vec<ServerEvent>> + Send + 'a>> {
        Box::pin(async move { Vec::new() })
    }
}

type TestServerHandle = (
    Arc<SubscriberHub>,
    Option<String>,
    watch::Sender<bool>,
    std::thread::JoinHandle<io::Result<()>>,
);

fn spawn_server(config: IpcServerConfig) -> io::Result<TestServerHandle> {
    spawn_server_with_handler(config, Arc::new(EchoHandler))
}

fn unique_token_path(label: &str) -> PathBuf {
    let n = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("aerogrid-test-{label}-{pid}-{n}.token"))
}

fn spawn_server_with_handler(
    mut config: IpcServerConfig,
    handler: Arc<dyn IpcServiceHandler>,
) -> io::Result<TestServerHandle> {
    if config.require_session_token && config.session_token_path.is_none() {
        config.session_token_path = Some(unique_token_path("srv"));
    }
    let hub = SubscriberHub::new();
    let server = IpcServer::bind(config, Arc::clone(&hub))?;
    let token = server.session_token().map(str::to_owned);
    let (tx, rx) = watch::channel(false);
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(server.serve(handler, rx))
    });
    Ok((hub, token, tx, handle))
}

#[test]
fn v2_rpc_round_trip_with_session_token() -> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("rpc-v2");
    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    let (_hub, token, shutdown, thread) = spawn_server(cfg)?;
    let token = token.ok_or("expected server session token")?;

    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.session_token = Some(token);
    client_cfg.require_session_token = true;
    let client = IpcClient::new(client_cfg);

    let req = ClientRequest::new(
        vec!["focus".to_owned(), "left".to_owned()],
        String::new(),
        None,
        None,
    );
    let ans = client.send_request(&req)?;
    assert_eq!(ans.exit_code, 0);
    assert_eq!(ans.stdout, "v2:focus left");
    assert!(ans.data.is_some());

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn wrong_session_token_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("wrong-token");
    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    let (_hub, _token, shutdown, thread) = spawn_server(cfg)?;

    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.session_token = Some("deadbeef".to_owned());
    client_cfg.require_session_token = true;
    let client = IpcClient::new(client_cfg);

    let req = ClientRequest::new(vec!["true".to_owned()], String::new(), None, None);
    let ans = client.send_request(&req)?;
    assert_eq!(ans.exit_code, 2);
    assert!(ans.stderr.contains("invalid or missing IPC session token"));

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn v1_downgrade_rejected_when_require_session_token_true() -> Result<(), Box<dyn std::error::Error>>
{
    let pipe = unique_pipe_path("v1-reject");
    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    let (_hub, _token, shutdown, thread) = spawn_server(cfg)?;

    // Send a raw v1 header over a verified client pipe handle.
    let mut raw =
        aero_ipc::win_sec::open_secure_pipe_client(pipe.to_str().ok_or("pipe path not UTF-8")?)?;
    aero_ipc::win_sec::verify_named_pipe_server(raw.as_raw_handle())?;
    raw.write_all(&PROTOCOL_VERSION_V1.to_le_bytes())?;
    raw.flush()?;
    let mut reply = [0u8; 4];
    raw.read_exact(&mut reply)?;
    assert_eq!(
        u32::from_le_bytes(reply),
        aero_ipc::PROTOCOL_VERSION_REJECTED
    );

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn unc_and_traversal_paths_rejected_on_client_and_server() {
    let bad_paths = [
        r"\\127.0.0.1\pipe\aerogrid",
        r"\\evil.host\share\aerogrid",
        r"\\.\pipe\..\evil",
        r"\\.\pipe\nested\pipe",
        r"\\.\pipe\",
    ];
    for bad in bad_paths {
        let cfg = IpcServerConfig::new(PathBuf::from(bad), "0.1.0 test");
        assert!(
            IpcServer::bind(cfg, SubscriberHub::new()).is_err(),
            "server accepted forbidden pipe path: {bad}"
        );

        let client = IpcClient::new(IpcClientConfig::new(PathBuf::from(bad)));
        let req = ClientRequest::new(vec!["true".to_owned()], String::new(), None, None);
        assert!(
            matches!(
                client.send_request(&req),
                Err(IpcClientError::Connect { .. })
            ),
            "client accepted forbidden pipe path: {bad}"
        );
    }
}

#[test]
fn concurrent_clients_across_first_and_subsequent_instances()
-> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("concurrent");
    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    let (_hub, token, shutdown, thread) = spawn_server(cfg)?;
    let token = token.ok_or("expected server session token")?;

    let mut handles = Vec::new();
    for i in 0..8 {
        let p = pipe.clone();
        let t = token.clone();
        handles.push(std::thread::spawn(move || -> Result<(), String> {
            let mut client_cfg = IpcClientConfig::new(p);
            client_cfg.session_token = Some(t);
            client_cfg.require_session_token = true;
            let client = IpcClient::new(client_cfg);
            let req = ClientRequest::new(vec![format!("req-{i}")], String::new(), None, None);
            let ans = client.send_request(&req).map_err(|e| e.to_string())?;
            if ans.stdout != format!("v2:req-{i}") {
                return Err(format!("unexpected stdout: {}", ans.stdout));
            }
            Ok(())
        }));
    }

    for h in handles {
        h.join().map_err(|_| "client thread panicked")??;
    }

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn subscribe_streams_ack_initial_and_live_events() -> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("subscribe");
    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    let (hub, token, shutdown, thread) = spawn_server(cfg)?;
    let token = token.ok_or("expected server session token")?;

    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.session_token = Some(token);
    client_cfg.require_session_token = true;
    let client = IpcClient::new(client_cfg);

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let sub_handle = std::thread::spawn(move || -> Result<Vec<String>, String> {
        let req = ClientRequest::new(
            vec!["subscribe".to_owned(), "focus-changed".to_owned()],
            String::new(),
            None,
            None,
        );
        let mut received = Vec::new();
        let mut ready_tx = Some(ready_tx);
        let stop_err = io::Error::new(io::ErrorKind::Interrupted, "done");
        let res = client.subscribe(&req, |line| {
            received.push(line.to_owned());
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(());
            }
            if received.len() >= 2 {
                return Err(io::Error::new(stop_err.kind(), stop_err.to_string()));
            }
            Ok(())
        });
        match res {
            Ok(()) => Ok(received),
            Err(IpcClientError::Io(e)) if e.kind() == io::ErrorKind::Interrupted => Ok(received),
            Err(e) => Err(e.to_string()),
        }
    });

    if ready_rx.recv_timeout(Duration::from_secs(5)).is_err() {
        let _ = shutdown.send(true);
        let sub_res = sub_handle.join().map_err(|_| "subscribe thread panicked")?;
        let _ = thread.join();
        return Err(format!("subscribe exited before ready: {sub_res:?}").into());
    }
    hub.publish(&ServerEvent::FocusChanged {
        window_id: Some(99),
        workspace: "2".to_owned(),
    });

    let lines = sub_handle
        .join()
        .map_err(|_| "subscribe thread panicked")??;
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("\"windowId\":7"));
    assert!(lines[1].contains("\"windowId\":99"));

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn pipe_squatting_rejected_by_first_pipe_instance_flag() -> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("squat");
    let cfg1 = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    let _server1 = IpcServer::bind(cfg1, SubscriberHub::new())?;

    // A second server attempting to bind the same active pipe name MUST fail because instance #0
    // is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`.
    let cfg2 = IpcServerConfig::new(pipe, "0.1.0 test");
    let second = IpcServer::bind(cfg2, SubscriberHub::new());
    assert!(
        second.is_err(),
        "expected second IpcServer::bind on active pipe to fail"
    );
    Ok(())
}

#[test]
fn client_rejects_v1_downgrade_from_raw_server_without_retrying()
-> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("client-downgrade");
    let pipe_str = pipe.to_str().ok_or("pipe path not UTF-8")?.to_owned();
    let first_handle = aero_ipc::win_sec::create_secure_pipe_instance(&pipe_str, true, 64 * 1024)?;

    let server_thread = std::thread::spawn(move || -> io::Result<u32> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async move {
            let mut pipe_srv = aero_ipc::win_sec::tokio_pipe_server_from_owned(first_handle)?;
            pipe_srv.connect().await?;
            let mut client_ver = [0u8; 4];
            pipe_srv.read_exact(&mut client_ver).await?;
            // Malicious/legacy server attempts to downgrade client to v1.
            pipe_srv
                .write_all(&PROTOCOL_VERSION_V1.to_le_bytes())
                .await?;
            pipe_srv.flush().await?;
            Ok(u32::from_le_bytes(client_ver))
        })
    });

    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.require_session_token = true;
    client_cfg.session_token = Some("unused-because-downgrade-fails-first".to_owned());
    let client = IpcClient::new(client_cfg);

    let req = ClientRequest::new(vec!["true".to_owned()], String::new(), None, None);
    let res = client.send_request(&req);
    assert!(
        matches!(res, Err(IpcClientError::DowngradeRejected)),
        "expected DowngradeRejected, got: {res:?}"
    );

    let seen_ver = server_thread
        .join()
        .map_err(|_| "mock server thread panicked")??;
    assert_eq!(seen_ver, PROTOCOL_VERSION_V2);
    Ok(())
}

#[test]
fn missing_session_token_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("missing-token");
    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    let (_hub, _token, shutdown, thread) = spawn_server(cfg)?;

    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.session_token = None;
    client_cfg.session_token_path = Some(unique_token_path("absent"));
    client_cfg.require_session_token = true;
    let client = IpcClient::new(client_cfg);

    let req = ClientRequest::new(vec!["true".to_owned()], String::new(), None, None);
    let ans = client.send_request(&req)?;
    assert_eq!(ans.exit_code, 2);
    assert!(ans.stderr.contains("invalid or missing IPC session token"));

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn read_only_mode_gates_mutating_and_sensitive_commands() -> Result<(), Box<dyn std::error::Error>>
{
    let pipe = unique_pipe_path("read-only");
    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    cfg.read_only = true;
    let (_hub, token, shutdown, thread) =
        spawn_server_with_handler(cfg, Arc::new(ReadOnlyGatingHandler))?;
    let token = token.ok_or("expected server session token")?;

    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.session_token = Some(token);
    client_cfg.require_session_token = true;
    let client = IpcClient::new(client_cfg);

    // Forbidden in `--read-only`: `trigger-binding` and `list-exec-env-vars`.
    let trigger_req = ClientRequest::new(
        vec![
            "trigger-binding".to_owned(),
            "--mode".to_owned(),
            "main".to_owned(),
            "alt-h".to_owned(),
        ],
        String::new(),
        None,
        None,
    );
    let trigger_ans = client.send_request(&trigger_req)?;
    assert_eq!(trigger_ans.exit_code, 2);
    assert!(trigger_ans.stderr.contains("--read-only"));

    let env_req = ClientRequest::new(
        vec!["list-exec-env-vars".to_owned()],
        String::new(),
        None,
        None,
    );
    let env_ans = client.send_request(&env_req)?;
    assert_eq!(env_ans.exit_code, 2);
    assert!(env_ans.stderr.contains("--read-only"));

    // Allowed in `--read-only`: read-only query commands.
    let monitors_req =
        ClientRequest::new(vec!["list-monitors".to_owned()], String::new(), None, None);
    let monitors_ans = client.send_request(&monitors_req)?;
    assert_eq!(monitors_ans.exit_code, 0);
    assert_eq!(monitors_ans.stdout, "v2:ro=true:list-monitors");

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn oversize_request_frame_rejected_without_stalling_server()
-> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("oversize-frame");
    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    let (_hub, token, shutdown, thread) = spawn_server(cfg)?;
    let token = token.ok_or("expected server session token")?;

    // Send a raw v2 handshake + valid auth frame + oversize length header (> MAX_REQUEST_FRAME_BYTES).
    let mut raw =
        aero_ipc::win_sec::open_secure_pipe_client(pipe.to_str().ok_or("pipe path not UTF-8")?)?;
    raw.set_read_timeout(Some(Duration::from_secs(2)));
    raw.set_write_timeout(Some(Duration::from_secs(2)));
    aero_ipc::win_sec::verify_named_pipe_server(raw.as_raw_handle())?;
    raw.write_all(&PROTOCOL_VERSION_V2.to_le_bytes())?;
    raw.flush()?;
    let mut ver_reply = [0u8; 4];
    raw.read_exact(&mut ver_reply)?;
    assert_eq!(u32::from_le_bytes(ver_reply), PROTOCOL_VERSION_V2);

    let auth = V2AuthFrame {
        token: Some(token.clone()),
        mode: ConnectionMode::Rpc,
    };
    write_frame(&mut raw, &auth, MAX_AUTH_FRAME_BYTES)?;

    let oversize_len = u32::try_from(MAX_REQUEST_FRAME_BYTES + 1)?;
    raw.write_all(&oversize_len.to_le_bytes())?;
    raw.flush()?;

    // Server must close the connection cleanly rather than allocating or stalling.
    let mut probe = [0u8; 16];
    let read_res = raw.read(&mut probe);
    assert!(
        matches!(read_res, Ok(0))
            || matches!(
                read_res,
                Err(ref e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::UnexpectedEof
                    )
            ),
        "expected server to close connection on oversize frame, got: {read_res:?}"
    );
    drop(raw);

    // Server must remain healthy for subsequent clients.
    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.session_token = Some(token);
    client_cfg.require_session_token = true;
    let client = IpcClient::new(client_cfg);
    let ans = client.send_request(&ClientRequest::new(
        vec!["still-alive".to_owned()],
        String::new(),
        None,
        None,
    ))?;
    assert_eq!(ans.exit_code, 0);
    assert_eq!(ans.stdout, "v2:still-alive");

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;
    Ok(())
}

#[test]
fn client_enforces_io_timeout_against_stalled_server() -> Result<(), Box<dyn std::error::Error>> {
    let pipe = unique_pipe_path("io-timeout");
    let pipe_str = pipe.to_str().ok_or("pipe path not UTF-8")?.to_owned();
    let first_handle = aero_ipc::win_sec::create_secure_pipe_instance(&pipe_str, true, 64 * 1024)?;
    let (done_tx, mut done_rx) = watch::channel(false);

    let server_thread = std::thread::spawn(move || -> io::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async move {
            let pipe_srv = aero_ipc::win_sec::tokio_pipe_server_from_owned(first_handle)?;
            pipe_srv.connect().await?;
            // Accept connection and intentionally stall without ever writing back.
            let _ = done_rx.changed().await;
            drop(pipe_srv);
            Ok(())
        })
    });

    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.io_timeout = Duration::from_millis(150);
    let client = IpcClient::new(client_cfg);

    let start = Instant::now();
    let req = ClientRequest::new(vec!["true".to_owned()], String::new(), None, None);
    let res = client.send_request(&req);
    let elapsed = start.elapsed();

    let _ = done_tx.send(true);
    server_thread
        .join()
        .map_err(|_| "stalled mock server thread panicked")??;

    assert!(
        matches!(res, Err(IpcClientError::Io(ref e)) if e.kind() == io::ErrorKind::TimedOut),
        "expected TimedOut error from stalled server, got: {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "expected prompt timeout near 150ms, took {elapsed:?}"
    );
    Ok(())
}

#[test]
fn on_disk_session_token_persists_authenticates_and_cleans_up_on_drop()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let token_path = tmp.path().join("session.token");
    let pipe = unique_pipe_path("on-disk-token");

    let mut cfg = IpcServerConfig::new(pipe.clone(), "0.1.0 test");
    cfg.require_session_token = true;
    cfg.session_token_path = Some(token_path.clone());
    let (_hub, token, shutdown, thread) = spawn_server(cfg)?;
    let expected_token = token.ok_or("expected server session token")?;

    assert!(
        token_path.exists(),
        "expected session.token to exist on disk"
    );
    let on_disk = std::fs::read_to_string(&token_path)?;
    assert_eq!(on_disk.len(), 64);
    assert!(
        on_disk.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected 64-char hex token on disk, got: {on_disk:?}"
    );
    assert_eq!(on_disk, expected_token);

    let mut client_cfg = IpcClientConfig::new(pipe);
    client_cfg.session_token = None;
    client_cfg.session_token_path = Some(token_path.clone());
    client_cfg.require_session_token = true;
    let client = IpcClient::new(client_cfg);

    let req = ClientRequest::new(vec!["list-monitors".to_owned()], String::new(), None, None);
    let ans = client.send_request(&req)?;
    assert_eq!(ans.exit_code, 0);
    assert_eq!(ans.stdout, "v2:list-monitors");

    let _ = shutdown.send(true);
    thread.join().map_err(|_| "server thread panicked")??;

    assert!(
        !token_path.exists(),
        "expected session.token to be cleaned up when IpcServer drops"
    );
    Ok(())
}
