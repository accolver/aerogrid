//! Synchronous, zero-runtime Unix domain socket IPC client for `aero-cli` (`TDD.md §5.2`).
//!
//! Enforces mutual peer UID verification (`SO_PEERCRED` / `getpeereid`) BEFORE transmitting
//! any session token or command bytes, 5 s read/write timeouts, `v2` protocol negotiation with
//! automatic `v1` fallback (strictly disabled when `require_session_token = true`), and
//! bounded-line JSONL `subscribe` streaming.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use crate::unix_sec::{read_sibling_session_token, verify_peer_uid};
use crate::{
    ClientRequest, ConnectionMode, FrameError, IPC_IO_TIMEOUT, MAX_AUTH_FRAME_BYTES,
    MAX_EVENT_LINE_BYTES, MAX_REQUEST_FRAME_BYTES, MAX_RESPONSE_FRAME_BYTES,
    PROTOCOL_VERSION_REJECTED, PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2, ServerAnswer, V2AuthFrame,
    read_frame, write_frame,
};

#[derive(Debug, Error)]
pub enum IpcClientError {
    #[error("failed to connect to aerogrid-daemon socket '{path}': {source}")]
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

fn exchange_request(
    stream: &mut UnixStream,
    negotiated: u32,
    request: &ClientRequest,
) -> Result<ServerAnswer, FrameError> {
    match write_frame(stream, request, MAX_REQUEST_FRAME_BYTES) {
        Ok(()) => read_frame(stream, MAX_RESPONSE_FRAME_BYTES),
        Err(FrameError::Io(err))
            if negotiated == PROTOCOL_VERSION_V2
                && matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
        {
            // The daemon can send a denial and close before the pipelined request
            // finishes writing. Only consume an already queued denial. This socket
            // is discarded on either outcome, never retried or used for streaming.
            if stream.set_nonblocking(true).is_ok() {
                if let Ok(answer) = read_frame::<_, ServerAnswer>(stream, MAX_RESPONSE_FRAME_BYTES)
                {
                    if answer.exit_code == 2 && answer.stderr == crate::TOKEN_DENIED {
                        return Ok(answer);
                    }
                }
            }
            Err(FrameError::Io(err))
        }
        Err(err) => Err(err),
    }
}

/// Configuration for synchronous `aero-cli` IPC requests.
#[derive(Debug, Clone)]
pub struct IpcClientConfig {
    pub socket_path: PathBuf,
    pub session_token: Option<String>,
    pub require_session_token: bool,
    pub io_timeout: Duration,
}

impl IpcClientConfig {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            session_token: None,
            require_session_token: false,
            io_timeout: IPC_IO_TIMEOUT,
        }
    }
}

/// Synchronous Unix domain socket client (`< 5 ms` round-trip, zero async runtime).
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
    /// Automatically falls back to `v1` if an upstream `AeroSpace` v1 server replies `1` and
    /// closes the connection (unless `require_session_token = true`).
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
        let mut stream = self.connect_and_authenticate()?;
        let negotiated = self.negotiate_version(&mut stream, PROTOCOL_VERSION_V2)?;
        if negotiated >= PROTOCOL_VERSION_V2 {
            let auth = V2AuthFrame {
                token: self.resolve_token()?,
                mode: ConnectionMode::Subscribe,
            };
            write_frame(&mut stream, &auth, MAX_AUTH_FRAME_BYTES)?;
        }
        // Read uniform `ServerAnswer` ACK frame BEFORE switching to JSONL streaming (`TDD.md §5.2`),
        // cleanly surfacing auth failures, invalid flags, and `MAX_SUBSCRIBERS` rejections!
        let ack = exchange_request(&mut stream, negotiated, request)?;
        if ack.exit_code != 0 {
            if ack.exit_code == 2 && ack.stderr == crate::TOKEN_DENIED {
                return Err(IpcClientError::AuthRejected);
            }
            return Err(IpcClientError::SubscribeRejected(ack.stderr));
        }

        // Streaming subscribe waits indefinitely for new events (clear read timeout after handshake).
        stream.set_read_timeout(None)?;
        let mut reader = BufReader::new(stream);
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
        let mut stream = self
            .connect_and_authenticate()
            .map_err(SendAttemptError::Fatal)?;
        let negotiated = self
            .negotiate_version(&mut stream, requested_version)
            .map_err(SendAttemptError::Fatal)?;

        if negotiated == PROTOCOL_VERSION_V1 && requested_version >= PROTOCOL_VERSION_V2 {
            if self.config.require_session_token {
                return Err(SendAttemptError::Fatal(IpcClientError::DowngradeRejected));
            }
            // Write request; if an upstream v1 server closed right after sending `1`, retry as v1.
            if write_frame(&mut stream, request, MAX_REQUEST_FRAME_BYTES).is_err() {
                return Err(SendAttemptError::RetryV1);
            }
            return match read_frame::<_, ServerAnswer>(&mut stream, MAX_RESPONSE_FRAME_BYTES) {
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
            write_frame(&mut stream, &auth, MAX_AUTH_FRAME_BYTES)
                .map_err(|e| SendAttemptError::Fatal(IpcClientError::Frame(e)))?;
        }
        exchange_request(&mut stream, negotiated, request)
            .map_err(|e| SendAttemptError::Fatal(IpcClientError::Frame(e)))
    }

    fn connect_and_authenticate(&self) -> Result<UnixStream, IpcClientError> {
        let stream = UnixStream::connect(&self.config.socket_path).map_err(|source| {
            IpcClientError::Connect {
                path: self.config.socket_path.clone(),
                source,
            }
        })?;
        stream.set_read_timeout(Some(self.config.io_timeout))?;
        stream.set_write_timeout(Some(self.config.io_timeout))?;
        // Mutual auth: verify server UID BEFORE sending any protocol bytes or session token!
        verify_peer_uid(stream.as_raw_fd()).map_err(IpcClientError::PeerAuth)?;
        Ok(stream)
    }

    fn negotiate_version(
        &self,
        stream: &mut UnixStream,
        requested_version: u32,
    ) -> Result<u32, IpcClientError> {
        stream.write_all(&requested_version.to_le_bytes())?;
        stream.flush()?;
        let mut reply_buf = [0u8; 4];
        stream.read_exact(&mut reply_buf)?;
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
        read_sibling_session_token(&self.config.socket_path).map_err(IpcClientError::Io)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_peer_preserves_queued_denial_above_auth_frame_size() -> io::Result<()> {
        let (mut client, mut peer) = UnixStream::pair()?;
        let denial = ServerAnswer::fail(crate::TOKEN_DENIED, "v".repeat(MAX_AUTH_FRAME_BYTES));
        assert!(write_frame(&mut peer, &denial, MAX_RESPONSE_FRAME_BYTES).is_ok());
        drop(peer);
        let request = ClientRequest::new(vec!["true".into()], String::new(), None, None);
        assert!(matches!(
            exchange_request(&mut client, PROTOCOL_VERSION_V2, &request),
            Ok(answer) if answer.exit_code == 2 && answer.stderr == crate::TOKEN_DENIED
        ));
        Ok(())
    }

    #[test]
    fn closed_peer_cannot_mask_failed_write_with_unrelated_answer() -> io::Result<()> {
        let request = ClientRequest::new(vec!["true".into()], String::new(), None, None);
        for answer in [
            ServerAnswer::ok("success", "test"),
            ServerAnswer::fail("other session token error", "test"),
        ] {
            let (mut client, mut peer) = UnixStream::pair()?;
            assert!(write_frame(&mut peer, &answer, MAX_RESPONSE_FRAME_BYTES).is_ok());
            drop(peer);
            assert!(matches!(
                exchange_request(&mut client, PROTOCOL_VERSION_V2, &request),
                Err(FrameError::Io(e)) if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)
            ));
        }
        Ok(())
    }
}
