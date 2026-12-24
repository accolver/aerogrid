//! Hardened async Tokio Unix domain socket IPC server (`TDD.md §5.2`, `feature = "server"`).

use std::fmt::Write as _;
use std::future::Future;
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aero_cli_args::ServerEventType;
use aero_cli_args::{CmdArgs, ParsedCmd, parse_cmd_args};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
#[cfg(unix)]
use tokio::sync::watch;

use crate::subscribe::SubscriberHub;
#[cfg(unix)]
use crate::unix_sec::{HardenedSocketDir, verify_peer_uid};
use crate::{
    ClientRequest, ConnectionMode, FieldPresence, FrameError, INITIAL_FRAME_RESERVE_BYTES,
    MAX_AUTH_FRAME_BYTES, MAX_CONCURRENT_RPCS, MAX_REQUEST_FRAME_BYTES, MAX_RESPONSE_FRAME_BYTES,
    MAX_SUBSCRIBERS, PROTOCOL_VERSION_REJECTED, PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2,
    ServerAnswer, ServerEvent, V2AuthFrame, constant_time_eq,
};
#[cfg(unix)]
use crate::{IPC_IO_TIMEOUT, validate_compat_tmp_socket_allowed};

#[cfg(all(test, target_os = "linux"))]
mod peer_identity;

/// Upper bound on total simultaneous accepted IPC sockets/pipes (pre-auth + RPC + subscribers).
pub(crate) const MAX_TOTAL_CONNECTIONS: usize = MAX_CONCURRENT_RPCS + MAX_SUBSCRIBERS + 32;

/// Server configuration for [`IpcServer`].
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct IpcServerConfig {
    pub socket_path: PathBuf,
    pub require_session_token: bool,
    pub compat_tmp_socket: bool,
    pub read_only: bool,
    pub io_timeout: Duration,
    pub server_version_and_hash: String,
}

#[cfg(unix)]
impl IpcServerConfig {
    pub fn new(socket_path: PathBuf, server_version_and_hash: impl Into<String>) -> Self {
        Self {
            socket_path,
            require_session_token: false,
            compat_tmp_socket: false,
            read_only: false,
            io_timeout: IPC_IO_TIMEOUT,
            server_version_and_hash: server_version_and_hash.into(),
        }
    }
}

/// Async handler trait invoked by [`IpcServer`] for RPC execution and initial `subscribe` snapshots.
///
/// Compiled unconditionally across Unix and Windows so `aero-daemon` builds on all CI targets.
pub trait IpcServiceHandler: Send + Sync + 'static {
    fn handle_rpc<'a>(
        &'a self,
        request: ClientRequest,
        negotiated_version: u32,
        read_only: bool,
    ) -> Pin<Box<dyn Future<Output = ServerAnswer> + Send + 'a>>;

    fn initial_subscribe_events<'a>(
        &'a self,
        events: &'a [ServerEventType],
    ) -> Pin<Box<dyn Future<Output = Vec<ServerEvent>> + Send + 'a>>;
}

/// Bound, hardened Unix domain socket IPC server (`TDD.md §5.2`).
#[cfg(unix)]
pub struct IpcServer {
    listener: UnixListener,
    socket_guard: HardenedSocketDir,
    socket_path: PathBuf,
    session_token: Option<String>,
    config: IpcServerConfig,
    hub: Arc<SubscriberHub>,
    rpc_permits: Arc<Semaphore>,
}

#[cfg(unix)]
impl std::fmt::Debug for IpcServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcServer")
            .field("socket_path", &self.socket_path)
            .field("require_session_token", &self.config.require_session_token)
            .field("read_only", &self.config.read_only)
            .finish_non_exhaustive()
    }
}

#[cfg(unix)]
impl IpcServer {
    /// Prepares the hardened `0700` directory + `flock(s.lock)`, binds the socket with `0600`
    /// permissions, and generates a 256-bit CSPRNG `session.token` if required.
    pub fn bind(config: IpcServerConfig, hub: Arc<SubscriberHub>) -> io::Result<Self> {
        validate_compat_tmp_socket_allowed(config.compat_tmp_socket, config.require_session_token)
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;

        let mut socket_guard = HardenedSocketDir::prepare(&config.socket_path)?;
        // Write (or remove stale) `session.token` BEFORE binding the socket so early clients never
        // observe a missing or stale token on daemon startup (`TDD.md §5.2`).
        let session_token = if config.require_session_token {
            let token = generate_session_token_hex()?;
            let _ = socket_guard.write_session_token_0600(&token)?;
            Some(token)
        } else {
            socket_guard.remove_session_token_if_present()?;
            None
        };

        let listener = UnixListener::bind(&config.socket_path)?;
        socket_guard.chmod_socket_0600()?;

        Ok(Self {
            listener,
            socket_guard,
            socket_path: config.socket_path.clone(),
            session_token,
            config,
            hub,
            rpc_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_RPCS)),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn session_token(&self) -> Option<&str> {
        self.session_token.as_deref()
    }

    /// Runs the accept loop until `shutdown_rx` changes to `true`, dropping `s.lock` on exit.
    pub async fn serve(
        self,
        handler: Arc<dyn IpcServiceHandler>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let _guard = self.serve_returning_guard(handler, shutdown_rx).await?;
        Ok(())
    }

    /// Runs the accept loop until `shutdown_rx` changes to `true`, returning the live
    /// [`HardenedSocketDir`] (`s.lock`) so daemon shutdown can keep the lock held across
    /// clean window restoration and WM teardown (`TDD.md §10.2` Layer 3).
    pub async fn serve_returning_guard(
        self,
        handler: Arc<dyn IpcServiceHandler>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> io::Result<HardenedSocketDir> {
        let shared = Arc::new(ServerShared {
            io_timeout: self.config.io_timeout,
            require_session_token: self.config.require_session_token,
            read_only: self.config.read_only,
            server_version_and_hash: self.config.server_version_and_hash,
            session_token: self.session_token,
            hub: self.hub,
            rpc_permits: self.rpc_permits,
            handler,
        });

        let conn_permits = Arc::new(Semaphore::new(MAX_TOTAL_CONNECTIONS));
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let Ok(conn_permit) = Arc::clone(&conn_permits).try_acquire_owned() else {
                                // Drop excess connections immediately without spawning unbounded tasks.
                                drop(stream);
                                continue;
                            };
                            let state = Arc::clone(&shared);
                            tokio::spawn(async move {
                                let _conn_guard = conn_permit;
                                let _ = handle_connection(stream, state).await;
                            });
                        }
                        Err(err) => {
                            if is_transient_accept_error(&err) {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                continue;
                            }
                            break;
                        }
                    }
                }
            }
        }
        shared.hub.close_all();
        Ok(self.socket_guard)
    }
}

pub(crate) struct ServerShared {
    pub(crate) io_timeout: Duration,
    pub(crate) require_session_token: bool,
    pub(crate) read_only: bool,
    pub(crate) server_version_and_hash: String,
    pub(crate) session_token: Option<String>,
    pub(crate) hub: Arc<SubscriberHub>,
    pub(crate) rpc_permits: Arc<Semaphore>,
    pub(crate) handler: Arc<dyn IpcServiceHandler>,
}

/// Reads the initial 4-byte little-endian client protocol version header.
///
/// Separated from [`finish_negotiate_and_authenticate`] so Windows Named Pipe servers can call
/// `verify_named_pipe_client` strictly after reading the first 4 bytes (`ImpersonateNamedPipeClient`
/// requires at least one read on the pipe).
pub(crate) async fn read_client_version<S: AsyncRead + Unpin>(
    stream: &mut S,
    timeout: Duration,
) -> io::Result<u32> {
    let mut ver_buf = [0u8; 4];
    tokio::time::timeout(timeout, stream.read_exact(&mut ver_buf))
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "version handshake read timed out")
        })??;
    Ok(u32::from_le_bytes(ver_buf))
}

pub(crate) async fn finish_negotiate_and_authenticate<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    client_ver: u32,
    state: &ServerShared,
) -> io::Result<(u32, ConnectionMode)> {
    let timeout = state.io_timeout;

    if client_ver == PROTOCOL_VERSION_REJECTED
        || (state.require_session_token && client_ver < PROTOCOL_VERSION_V2)
    {
        let _ = tokio::time::timeout(
            timeout,
            stream.write_all(&PROTOCOL_VERSION_REJECTED.to_le_bytes()),
        )
        .await;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "protocol version rejected by daemon",
        ));
    }

    let negotiated = client_ver.clamp(PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2);
    tokio::time::timeout(timeout, stream.write_all(&negotiated.to_le_bytes()))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "version reply write timed out"))??;

    let mut mode = ConnectionMode::Rpc;
    if negotiated >= PROTOCOL_VERSION_V2 {
        let auth: V2AuthFrame =
            tokio::time::timeout(timeout, read_frame_async(stream, MAX_AUTH_FRAME_BYTES))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "auth frame read timed out"))?
                .map_err(frame_err_to_io)?;
        mode = auth.mode;
        if let Some(ref expected) = state.session_token {
            let valid = auth
                .token
                .as_deref()
                .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()));
            if !valid {
                let denied =
                    ServerAnswer::fail(crate::TOKEN_DENIED, &state.server_version_and_hash);
                let _ = tokio::time::timeout(
                    timeout,
                    write_frame_async(stream, &denied, MAX_RESPONSE_FRAME_BYTES),
                )
                .await;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "invalid IPC session token",
                ));
            }
        }
    }
    Ok((negotiated, mode))
}

#[cfg(unix)]
async fn handle_connection(mut stream: UnixStream, state: Arc<ServerShared>) -> io::Result<()> {
    // 1. Mutual peer UID check BEFORE reading untrusted frames.
    verify_peer_uid(stream.as_raw_fd())?;
    let client_ver = read_client_version(&mut stream, state.io_timeout).await?;
    handle_stream_after_version(stream, client_ver, state).await
}

/// Shared post-version handshake, auth, RPC dispatch, and `subscribe` streaming loop reused by
/// both Unix domain sockets (`server.rs`) and Windows Named Pipes (`win_server.rs`).
pub(crate) async fn handle_stream_after_version<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    client_ver: u32,
    state: Arc<ServerShared>,
) -> io::Result<()> {
    let timeout = state.io_timeout;
    let (negotiated, mode) =
        finish_negotiate_and_authenticate(&mut stream, client_ver, &state).await?;

    // 4. Read `ClientRequest` frame under 1 MiB cap + 5 s timeout.
    let request: ClientRequest = tokio::time::timeout(
        timeout,
        read_frame_async(&mut stream, MAX_REQUEST_FRAME_BYTES),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "request frame read timed out"))?
    .map_err(frame_err_to_io)?;

    let parsed_subscribe = match parse_cmd_args(&request.args) {
        ParsedCmd::Cmd(CmdArgs::Subscribe {
            events,
            send_initial,
        }) => Some((events, send_initial)),
        _ => None,
    };

    if mode == ConnectionMode::Subscribe || parsed_subscribe.is_some() {
        return handle_subscribe_stream(stream, state, negotiated, request, parsed_subscribe).await;
    }

    // 5. Acquire bounded RPC slot (max 64 concurrent RPCs).
    let Ok(_permit) = state.rpc_permits.clone().try_acquire_owned() else {
        let busy = ServerAnswer::fail(
            "ERROR: server busy (max 64 concurrent RPC requests reached)",
            &state.server_version_and_hash,
        )
        .strip_for_protocol(negotiated);
        let _ = tokio::time::timeout(
            timeout,
            write_frame_async(&mut stream, &busy, MAX_RESPONSE_FRAME_BYTES),
        )
        .await;
        return Ok(());
    };

    let missing_v1_keys = negotiated == PROTOCOL_VERSION_V1
        && (request.window_id == FieldPresence::Omitted
            || request.workspace == FieldPresence::Omitted);

    let mut answer = state
        .handler
        .handle_rpc(request, negotiated, state.read_only)
        .await
        .strip_for_protocol(negotiated);

    if missing_v1_keys {
        if !answer.stderr.is_empty() && !answer.stderr.ends_with('\n') {
            answer.stderr.push('\n');
        }
        answer.stderr.push_str(
            "WARNING: v1 ClientRequest omitted 'windowId' or 'workspace' JSON key; defaulting to null",
        );
    }

    tokio::time::timeout(
        timeout,
        write_frame_async(&mut stream, &answer, MAX_RESPONSE_FRAME_BYTES),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "response frame write timed out"))?
    .map_err(frame_err_to_io)?;
    Ok(())
}

async fn handle_subscribe_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    state: Arc<ServerShared>,
    negotiated: u32,
    request: ClientRequest,
    parsed_subscribe: Option<(Vec<ServerEventType>, bool)>,
) -> io::Result<()> {
    let timeout = state.io_timeout;
    let Some((events, send_initial)) = parsed_subscribe else {
        let err_msg = match parse_cmd_args(&request.args) {
            ParsedCmd::Failure { msg, .. } => msg,
            ParsedCmd::Help(help) => help,
            ParsedCmd::Cmd(_) => "expected `subscribe` command on subscribe stream".to_owned(),
        };
        let fail = ServerAnswer::fail(err_msg, &state.server_version_and_hash)
            .strip_for_protocol(negotiated);
        let _ = tokio::time::timeout(
            timeout,
            write_frame_async(&mut stream, &fail, MAX_RESPONSE_FRAME_BYTES),
        )
        .await;
        return Ok(());
    };

    // Register subscriber BEFORE capturing initial snapshot so live events emitted during
    // snapshot computation are never dropped (`TDD.md §5.2`).
    let handle = match state.hub.register(&events, negotiated, Vec::new()) {
        Ok(h) => h,
        Err(msg) => {
            let fail = ServerAnswer::fail(msg, &state.server_version_and_hash)
                .strip_for_protocol(negotiated);
            let _ = tokio::time::timeout(
                timeout,
                write_frame_async(&mut stream, &fail, MAX_RESPONSE_FRAME_BYTES),
            )
            .await;
            return Ok(());
        }
    };

    let initial = if send_initial {
        state.handler.initial_subscribe_events(&events).await
    } else {
        Vec::new()
    };

    // Send uniform length-prefixed `ServerAnswer` ACK (`exitCode == 0`) BEFORE entering JSONL
    // streaming mode so auth, argument, and capacity errors use one consistent wire frame!
    let ack = ServerAnswer::ok("", &state.server_version_and_hash).strip_for_protocol(negotiated);
    if tokio::time::timeout(
        timeout,
        write_frame_async(&mut stream, &ack, MAX_RESPONSE_FRAME_BYTES),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "subscribe ACK write timed out"))?
    .is_err()
    {
        return Ok(());
    }

    for event in initial {
        if !write_subscribe_event_line(&mut stream, &event, negotiated, timeout).await {
            return Ok(());
        }
    }

    let mut eof_probe = [0u8; 1];
    loop {
        tokio::select! {
            batch = handle.queue().next_batch() => {
                if batch.is_empty() {
                    break;
                }
                for event in batch {
                    if !write_subscribe_event_line(&mut stream, &event, negotiated, timeout).await {
                        return Ok(());
                    }
                }
            }
            read_res = stream.read(&mut eof_probe) => {
                match read_res {
                    Ok(0) | Err(_) => break, // Peer closed/errored -> release subscriber slot immediately!
                    Ok(_) => {}
                }
            }
        }
    }
    Ok(())
}

async fn write_subscribe_event_line<W: AsyncWrite + Unpin>(
    stream: &mut W,
    event: &ServerEvent,
    negotiated: u32,
    timeout: Duration,
) -> bool {
    if event.is_v2_only() && negotiated < PROTOCOL_VERSION_V2 {
        return true;
    }
    let Ok(mut line) = event.to_sorted_json_line() else {
        return true;
    };
    line.push('\n');
    matches!(
        tokio::time::timeout(timeout, stream.write_all(line.as_bytes())).await,
        Ok(Ok(()))
    )
}

#[cfg(unix)]
fn is_transient_accept_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) {
        return true;
    }
    matches!(
        err.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

pub(crate) fn generate_session_token_hex() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| io::Error::other(format!("CSPRNG failed: {err}")))?;
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

fn frame_err_to_io(err: FrameError) -> io::Error {
    match err {
        FrameError::Io(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

/// Async counterpart of [`crate::write_frame`] with strict size cap.
pub async fn write_frame_async<W, T>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: Serialize + Sync,
{
    let payload = serde_json::to_vec(value)?;
    if payload.is_empty() {
        return Err(FrameError::EmptyFrame);
    }
    if payload.len() > max_bytes {
        return Err(FrameError::FrameTooLarge {
            len: payload.len(),
            max: max_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| FrameError::FrameTooLarge {
        len: payload.len(),
        max: max_bytes,
    })?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len_u32.to_le_bytes());
    frame.extend_from_slice(&payload);
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Async counterpart of [`crate::read_frame`] checking `max_bytes` BEFORE allocating.
pub async fn read_frame_async<R, T>(reader: &mut R, max_bytes: usize) -> Result<T, FrameError>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len_u32 = u32::from_le_bytes(len_buf);
    let len = usize::try_from(len_u32).map_err(|_| FrameError::FrameTooLarge {
        len: usize::MAX,
        max: max_bytes,
    })?;
    if len == 0 {
        return Err(FrameError::EmptyFrame);
    }
    if len > max_bytes {
        return Err(FrameError::FrameTooLarge {
            len,
            max: max_bytes,
        });
    }
    let mut payload = Vec::with_capacity(len.min(INITIAL_FRAME_RESERVE_BYTES));
    let mut limited = reader.take(u64::from(len_u32));
    limited.read_to_end(&mut payload).await?;
    if payload.len() != len {
        return Err(FrameError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "truncated IPC frame: expected {len} bytes, read {}",
                payload.len()
            ),
        )));
    }
    let decoded = serde_json::from_slice(&payload)?;
    Ok(decoded)
}
