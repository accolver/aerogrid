//! Hardened async Tokio Windows Named Pipe IPC server (`TDD.md §5.2`, `feature = "server"`).
//!
//! Creates SDDL-hardened overlapped pipe instances via [`crate::win_sec::create_tokio_pipe_server`]
//! (instance #0 with `FILE_FLAG_FIRST_PIPE_INSTANCE`, instances #1..N without), reads the 4-byte
//! LE protocol version header BEFORE calling [`crate::win_sec::verify_named_pipe_client`], and
//! reuses [`crate::server::handle_stream_after_version`] with zero protocol duplication.

use std::io;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::{Semaphore, watch};

use crate::server::{
    IpcServiceHandler, MAX_TOTAL_CONNECTIONS, ServerShared, generate_session_token_hex,
    handle_stream_after_version, read_client_version,
};
use crate::subscribe::SubscriberHub;
use crate::win_sec::{
    create_secure_pipe_instance, create_tokio_pipe_server, default_windows_session_token_path,
    tokio_pipe_server_from_owned, verify_named_pipe_client, write_private_windows_file_atomic,
};
use crate::{
    IPC_IO_TIMEOUT, MAX_CONCURRENT_RPCS, validate_compat_tmp_socket_allowed,
    validate_windows_pipe_path,
};

/// Default in/out buffer size for Named Pipe instances (64 KiB).
const PIPE_BUFFER_SIZE: u32 = 64 * 1024;

/// Server configuration for Windows [`IpcServer`].
#[derive(Debug, Clone)]
pub struct IpcServerConfig {
    pub socket_path: PathBuf,
    pub require_session_token: bool,
    pub session_token_path: Option<PathBuf>,
    pub compat_tmp_socket: bool,
    pub read_only: bool,
    pub io_timeout: Duration,
    pub server_version_and_hash: String,
}

impl IpcServerConfig {
    pub fn new(socket_path: PathBuf, server_version_and_hash: impl Into<String>) -> Self {
        Self {
            socket_path,
            require_session_token: false,
            session_token_path: None,
            compat_tmp_socket: false,
            read_only: false,
            io_timeout: IPC_IO_TIMEOUT,
            server_version_and_hash: server_version_and_hash.into(),
        }
    }
}

/// Bound, SDDL-hardened Windows Named Pipe IPC server (`TDD.md §5.2`).
pub struct IpcServer {
    first_pipe: Option<OwnedHandle>,
    socket_path: PathBuf,
    pipe_name: String,
    session_token: Option<String>,
    token_file_path: Option<PathBuf>,
    config: IpcServerConfig,
    hub: Arc<SubscriberHub>,
    rpc_permits: Arc<Semaphore>,
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        if let Some(path) = self.token_file_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl std::fmt::Debug for IpcServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcServer")
            .field("socket_path", &self.socket_path)
            .field("require_session_token", &self.config.require_session_token)
            .field("read_only", &self.config.read_only)
            .finish_non_exhaustive()
    }
}

impl IpcServer {
    /// Validates the pipe path strictly, creates instance #0 with `FILE_FLAG_FIRST_PIPE_INSTANCE`
    /// and the current user's SDDL (`D:(A;;GA;;;<SID>)S:(ML;;NW;;;ME)`), and generates a 256-bit
    /// CSPRNG session token when `require_session_token = true`.
    pub fn bind(config: IpcServerConfig, hub: Arc<SubscriberHub>) -> io::Result<Self> {
        validate_compat_tmp_socket_allowed(config.compat_tmp_socket, config.require_session_token)
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;

        let pipe_name = config
            .socket_path
            .to_str()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Windows named pipe path must be valid UTF-8",
                )
            })?
            .to_owned();
        validate_windows_pipe_path(&pipe_name)
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;

        // Instance #0 MUST use `is_first = true` (`FILE_FLAG_FIRST_PIPE_INSTANCE`).
        // Keep it as `OwnedHandle` until `serve()` so `bind()` works outside a Tokio runtime,
        // and bind BEFORE writing `session.token` so a failed bind never overwrites an active daemon's token.
        let first_pipe = create_secure_pipe_instance(&pipe_name, true, PIPE_BUFFER_SIZE)?;

        let (session_token, token_file_path) = if config.require_session_token {
            let token = generate_session_token_hex()?;
            let token_path = match config.session_token_path.clone() {
                Some(path) => path,
                None => default_windows_session_token_path()?,
            };
            write_private_windows_file_atomic(&token_path, token.as_bytes())?;
            (Some(token), Some(token_path))
        } else {
            (None, None)
        };

        Ok(Self {
            first_pipe: Some(first_pipe),
            socket_path: config.socket_path.clone(),
            pipe_name,
            session_token,
            token_file_path,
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

    /// Runs the accept loop until `shutdown_rx` changes to `true`.
    pub async fn serve(
        mut self,
        handler: Arc<dyn IpcServiceHandler>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let shared = Arc::new(ServerShared {
            io_timeout: self.config.io_timeout,
            require_session_token: self.config.require_session_token,
            read_only: self.config.read_only,
            server_version_and_hash: self.config.server_version_and_hash.clone(),
            session_token: self.session_token.clone(),
            hub: Arc::clone(&self.hub),
            rpc_permits: Arc::clone(&self.rpc_permits),
            handler,
        });

        let conn_permits = Arc::new(Semaphore::new(MAX_TOTAL_CONNECTIONS));
        let first_pipe = self
            .first_pipe
            .take()
            .ok_or_else(|| io::Error::other("IpcServer first pipe handle already consumed"))?;
        let mut current_pipe = tokio_pipe_server_from_owned(first_pipe)?;

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                connected = current_pipe.connect() => {
                    match connected {
                        Ok(()) => {
                            // Instances #1..N MUST use `is_first = false`.
                            let Ok(next_pipe) = create_tokio_pipe_server(
                                &self.pipe_name,
                                false,
                                PIPE_BUFFER_SIZE,
                            ) else {
                                // Keep serving using the existing handle instead of killing the accept loop.
                                let _ = current_pipe.disconnect();
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                continue;
                            };
                            let client_pipe = std::mem::replace(&mut current_pipe, next_pipe);

                            let Ok(conn_permit) = Arc::clone(&conn_permits).try_acquire_owned() else {
                                drop(client_pipe);
                                continue;
                            };
                            let state = Arc::clone(&shared);
                            tokio::spawn(async move {
                                let _conn_guard = conn_permit;
                                let _ = handle_pipe_connection(client_pipe, state).await;
                            });
                        }
                        Err(err) => {
                            if is_transient_pipe_error(&err) {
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
        Ok(())
    }
}

async fn handle_pipe_connection(
    mut pipe: NamedPipeServer,
    state: Arc<ServerShared>,
) -> io::Result<()> {
    // 1. Read the 4-byte LE version header BEFORE calling `verify_named_pipe_client`
    //    (Win32 `ImpersonateNamedPipeClient` requires at least one read on the pipe).
    let client_ver = read_client_version(&mut pipe, state.io_timeout).await?;

    // 2. Verify client SID, session ID, and Medium+ integrity level (non-async, `!Send` guard).
    verify_named_pipe_client(pipe.as_raw_handle())?;

    // 3. Reuse shared protocol handshake, auth, RPC dispatch, and subscribe streaming loop.
    handle_stream_after_version(pipe, client_ver, state).await
}

fn is_transient_pipe_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}
