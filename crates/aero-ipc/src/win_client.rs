//! Synchronous, zero-runtime Windows Named Pipe IPC client for `aero-cli` (`TDD.md §5.2`).
//!
//! Enforces strict `\\.\pipe\` path validation, mutual server verification (pipe owner SID,
//! live server process token SID, session ID, and Medium+ integrity level) BEFORE transmitting
//! any protocol bytes or session token, `v2` protocol negotiation with downgrade protection,
//! and bounded-line JSONL `subscribe` streaming.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::win_sec::{
    TimedPipeStream, default_windows_session_token_path, open_secure_pipe_client,
    read_windows_session_token, verify_named_pipe_server,
};
use crate::{
    ClientRequest, ConnectionMode, FrameError, IPC_IO_TIMEOUT, MAX_AUTH_FRAME_BYTES,
    MAX_EVENT_LINE_BYTES, MAX_REQUEST_FRAME_BYTES, MAX_RESPONSE_FRAME_BYTES,
    PROTOCOL_VERSION_REJECTED, PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2, ServerAnswer, V2AuthFrame,
    read_frame, validate_windows_pipe_path, write_frame,
};

#[derive(Debug, Error)]
pub enum IpcClientError {
    #[error("failed to connect to aerogrid-daemon pipe '{path}': {source}")]
    Connect { path: PathBuf, source: io::Error },
    #[error("peer authentication failed: {0}")]
    PeerAuth(io::Error),
    #[error("server rejected protocol version or session token")]
    AuthRejected,
    #[error("server rejected subscribe request: {0}")]
    SubscribeRejected(String),
    #[error("server attempted v1 protocol downgrade while session token is required")]
    DowngradeRejected,
    #[error("protocol framing error: {0}")]
    Frame(#[from] FrameError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("event line exceeded {MAX_EVENT_LINE_BYTES} bytes")]
    EventLineTooLarge,
}

/// Configuration for synchronous Windows `aero-cli` IPC requests.
#[derive(Debug, Clone)]
pub struct IpcClientConfig {
    pub socket_path: PathBuf,
    pub session_token: Option<String>,
    pub session_token_path: Option<PathBuf>,
    pub require_session_token: bool,
    pub io_timeout: Duration,
}

impl IpcClientConfig {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            session_token: None,
            session_token_path: None,
            require_session_token: false,
            io_timeout: IPC_IO_TIMEOUT,
        }
    }
}

/// Synchronous Windows Named Pipe client (`< 5 ms` round-trip, zero async runtime).
#[derive(Debug, Clone)]
pub struct IpcClient {
    config: IpcClientConfig,
}

impl IpcClient {
    pub fn new(config: IpcClientConfig) -> Self {
        Self { config }
    }

    /// Sends a single RPC request and returns the daemon's [`ServerAnswer`].
    ///
    /// Automatically falls back to `v1` if a server negotiates `v1` (strictly forbidden when
    /// `require_session_token = true`).
    pub fn send_request(&self, request: &ClientRequest) -> Result<ServerAnswer, IpcClientError> {
        match self.send_request_with_version(request, PROTOCOL_VERSION_V2) {
            Ok(ans) => Ok(ans),
            Err(SendAttemptError::RetryV1) => {
                if self.config.require_session_token {
                    return Err(IpcClientError::DowngradeRejected);
                }
                self.send_request_with_version(request, PROTOCOL_VERSION_V1)
                    .map_err(SendAttemptError::into_client_error)
            }
            Err(err) => Err(err.into_client_error()),
        }
    }

    /// Opens a long-lived `subscribe` JSONL stream and invokes `on_line` for each event line.
    pub fn subscribe(
        &self,
        request: &ClientRequest,
        mut on_line: impl FnMut(&str) -> io::Result<()>,
    ) -> Result<(), IpcClientError> {
        let mut pipe = self.connect_and_authenticate()?;
        let negotiated = self.negotiate_version(&mut pipe, PROTOCOL_VERSION_V2)?;
        if negotiated >= PROTOCOL_VERSION_V2 {
            let auth = V2AuthFrame {
                token: self.resolve_token()?,
                mode: ConnectionMode::Subscribe,
            };
            write_frame(&mut pipe, &auth, MAX_AUTH_FRAME_BYTES)?;
        }
        write_frame(&mut pipe, request, MAX_REQUEST_FRAME_BYTES)?;
        let ack: ServerAnswer = read_frame(&mut pipe, MAX_RESPONSE_FRAME_BYTES)?;
        if ack.exit_code != 0 {
            if ack.exit_code == 2 && ack.stderr == crate::TOKEN_DENIED {
                return Err(IpcClientError::AuthRejected);
            }
            return Err(IpcClientError::SubscribeRejected(ack.stderr));
        }

        // Streaming subscribe waits indefinitely for new events (clear read timeout after handshake).
        pipe.set_read_timeout(None);
        let mut reader = BufReader::new(pipe);
        let mut line_buf = Vec::new();
        loop {
            line_buf.clear();
            let mut limited = (&mut reader).take((MAX_EVENT_LINE_BYTES as u64) + 1);
            let read_bytes = limited.read_until(b'\n', &mut line_buf)?;
            if read_bytes == 0 {
                break;
            }
            if line_buf.len() > MAX_EVENT_LINE_BYTES {
                return Err(IpcClientError::EventLineTooLarge);
            }
            while matches!(line_buf.last(), Some(b'\n' | b'\r')) {
                line_buf.pop();
            }
            if line_buf.is_empty() {
                continue;
            }
            let text = std::str::from_utf8(&line_buf).map_err(|err| {
                IpcClientError::Io(io::Error::new(io::ErrorKind::InvalidData, err))
            })?;
            on_line(text)?;
        }
        Ok(())
    }

    fn send_request_with_version(
        &self,
        request: &ClientRequest,
        requested_version: u32,
    ) -> Result<ServerAnswer, SendAttemptError> {
        let mut pipe = self
            .connect_and_authenticate()
            .map_err(SendAttemptError::Fatal)?;
        let negotiated = self
            .negotiate_version(&mut pipe, requested_version)
            .map_err(SendAttemptError::Fatal)?;

        if negotiated == PROTOCOL_VERSION_V1 && requested_version >= PROTOCOL_VERSION_V2 {
            if self.config.require_session_token {
                return Err(SendAttemptError::Fatal(IpcClientError::DowngradeRejected));
            }
            if write_frame(&mut pipe, request, MAX_REQUEST_FRAME_BYTES).is_err() {
                return Err(SendAttemptError::RetryV1);
            }
            return match read_frame::<_, ServerAnswer>(&mut pipe, MAX_RESPONSE_FRAME_BYTES) {
                Ok(ans) => Ok(ans),
                Err(FrameError::Io(err))
                    if matches!(
                        err.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    Err(SendAttemptError::RetryV1)
                }
                Err(err) => Err(SendAttemptError::Fatal(IpcClientError::Frame(err))),
            };
        }

        if negotiated >= PROTOCOL_VERSION_V2 {
            let auth = V2AuthFrame {
                token: self.resolve_token().map_err(SendAttemptError::Fatal)?,
                mode: ConnectionMode::Rpc,
            };
            write_frame(&mut pipe, &auth, MAX_AUTH_FRAME_BYTES)
                .map_err(|e| SendAttemptError::Fatal(IpcClientError::Frame(e)))?;
        }

        write_frame(&mut pipe, request, MAX_REQUEST_FRAME_BYTES)
            .map_err(|e| SendAttemptError::Fatal(IpcClientError::Frame(e)))?;
        read_frame(&mut pipe, MAX_RESPONSE_FRAME_BYTES)
            .map_err(|e| SendAttemptError::Fatal(IpcClientError::Frame(e)))
    }

    fn connect_and_authenticate(&self) -> Result<TimedPipeStream, IpcClientError> {
        let pipe_path =
            self.config
                .socket_path
                .to_str()
                .ok_or_else(|| IpcClientError::Connect {
                    path: self.config.socket_path.clone(),
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Windows named pipe path must be valid UTF-8",
                    ),
                })?;

        validate_windows_pipe_path(pipe_path).map_err(|msg| IpcClientError::Connect {
            path: self.config.socket_path.clone(),
            source: io::Error::new(io::ErrorKind::InvalidInput, msg),
        })?;

        let mut pipe =
            open_secure_pipe_client(pipe_path).map_err(|source| IpcClientError::Connect {
                path: self.config.socket_path.clone(),
                source,
            })?;
        pipe.set_read_timeout(Some(self.config.io_timeout));
        pipe.set_write_timeout(Some(self.config.io_timeout));

        // Mutual auth: verify pipe owner SID, live server process token SID, session ID, and
        // integrity level BEFORE transmitting any protocol bytes or session token!
        verify_named_pipe_server(pipe.as_raw_handle()).map_err(IpcClientError::PeerAuth)?;
        Ok(pipe)
    }

    fn negotiate_version(
        &self,
        pipe: &mut TimedPipeStream,
        requested_version: u32,
    ) -> Result<u32, IpcClientError> {
        pipe.write_all(&requested_version.to_le_bytes())?;
        pipe.flush()?;
        let mut reply_buf = [0u8; 4];
        pipe.read_exact(&mut reply_buf)?;
        let negotiated = u32::from_le_bytes(reply_buf);
        if negotiated == PROTOCOL_VERSION_REJECTED {
            return Err(IpcClientError::AuthRejected);
        }
        if self.config.require_session_token && negotiated < PROTOCOL_VERSION_V2 {
            return Err(IpcClientError::DowngradeRejected);
        }
        Ok(negotiated)
    }

    fn resolve_token(&self) -> Result<Option<String>, IpcClientError> {
        if let Some(ref tok) = self.config.session_token {
            return Ok(Some(tok.clone()));
        }
        if let Ok(env_tok) = std::env::var("AEROGRID_SESSION_TOKEN")
            && !env_tok.is_empty()
        {
            return Ok(Some(env_tok));
        }
        let path = match self.config.session_token_path {
            Some(ref p) => p.clone(),
            None => match default_windows_session_token_path() {
                Ok(p) => p,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(IpcClientError::Io(err)),
            },
        };
        read_windows_session_token(&path).map_err(IpcClientError::Io)
    }
}

enum SendAttemptError {
    RetryV1,
    Fatal(IpcClientError),
}

impl SendAttemptError {
    fn into_client_error(self) -> IpcClientError {
        match self {
            Self::RetryV1 => IpcClientError::Io(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "server closed connection during v1 fallback",
            )),
            Self::Fatal(err) => err,
        }
    }
}
