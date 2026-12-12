#![forbid(unsafe_code)]

//! Hardened `v1`/`v2` IPC wire framing and request/response schemas (TDD.md §5.2).
//!
//! Default features stay synchronous and zero-runtime so `aero-cli` keeps `< 5 ms` cold start.

use std::io::{self, Read, Write};

use aero_cli_args::ExitCode;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// Upstream `AeroSpace` `SOCKET_PROTOCOL_VERSION = 1` wire parity.
pub const PROTOCOL_VERSION_V1: u32 = 1;
/// Hardened `aerospace-rs` v2 protocol (session tokens, structured `data`, extended events).
pub const PROTOCOL_VERSION_V2: u32 = 2;

/// Hard server limit on incoming request payload size (1 MiB, TDD.md §5.2).
pub const MAX_REQUEST_FRAME_BYTES: usize = 1024 * 1024;
/// Hard limit on response payload size (16 MiB, TDD.md §5.2).
pub const MAX_RESPONSE_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Upstream explicit `--stdin` line cap (TDD.md §5.1).
pub const MAX_STDIN_LINES: usize = 1000;
/// Cap initial frame read pre-allocation to prevent 4-byte-header memory amplification attacks.
const INITIAL_FRAME_RESERVE_BYTES: usize = 64 * 1024;

/// Double-optional JSON field distinguishing omitted vs explicit `null` vs value (TDD.md §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FieldPresence<T> {
    #[default]
    Omitted,
    Null,
    Value(T),
}

impl<T> FieldPresence<T> {
    pub const fn is_omitted(&self) -> bool {
        matches!(self, Self::Omitted)
    }

    /// Converts an `Option<T>` into explicit wire presence (`None => Null`), matching upstream
    /// `clientServer.swift` so `v1` servers never emit incomplete-JSON warnings.
    pub fn from_option(value: Option<T>) -> Self {
        match value {
            Some(v) => Self::Value(v),
            None => Self::Null,
        }
    }
}

impl<T: Serialize> Serialize for FieldPresence<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Omitted | Self::Null => serializer.serialize_none(),
            Self::Value(v) => serializer.serialize_some(v),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FieldPresence<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(|opt| match opt {
            Some(v) => Self::Value(v),
            None => Self::Null,
        })
    }
}

/// Wire request matching upstream `ClientRequest` JSON schema (TDD.md §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRequest {
    pub args: Vec<String>,
    pub stdin: String,
    #[serde(
        rename = "windowId",
        default,
        skip_serializing_if = "FieldPresence::is_omitted"
    )]
    pub window_id: FieldPresence<u64>,
    #[serde(default, skip_serializing_if = "FieldPresence::is_omitted")]
    pub workspace: FieldPresence<String>,
}

impl ClientRequest {
    /// Builds a wire-canonical `ClientRequest` emitting explicit `null` when optional target
    /// fields are unset (matching upstream `clientServer.swift:43-44`).
    pub fn new(
        args: Vec<String>,
        stdin: String,
        window_id: Option<u64>,
        workspace: Option<String>,
    ) -> Self {
        Self {
            args,
            stdin,
            window_id: FieldPresence::from_option(window_id),
            workspace: FieldPresence::from_option(workspace),
        }
    }
}

#[expect(
    clippy::ref_option,
    reason = "serde skip_serializing_if requires &FieldType"
)]
fn is_none_or_json_null(value: &Option<serde_json::Value>) -> bool {
    matches!(value, None | Some(serde_json::Value::Null))
}

fn deserialize_optional_non_null_json<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        None | Some(serde_json::Value::Null) => None,
        Some(other) => Some(other),
    })
}

/// Wire response matching upstream `ServerAnswer` JSON schema + optional v2 `data` (TDD.md §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerAnswer {
    #[serde(rename = "exitCode")]
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    #[serde(rename = "serverVersionAndHash")]
    pub server_version_and_hash: String,
    #[serde(
        default,
        skip_serializing_if = "is_none_or_json_null",
        deserialize_with = "deserialize_optional_non_null_json"
    )]
    pub data: Option<serde_json::Value>,
}

impl ServerAnswer {
    pub fn ok(stdout: impl Into<String>, server_version_and_hash: impl Into<String>) -> Self {
        Self {
            exit_code: ExitCode::Success.as_i32(),
            stdout: stdout.into(),
            stderr: String::new(),
            server_version_and_hash: server_version_and_hash.into(),
            data: None,
        }
    }

    /// Attaches structured `v2` response data, normalizing `Value::Null` to `None` so `v1`
    /// parity and JSON round-tripping never leak `"data":null`.
    #[must_use]
    pub fn with_data(mut self, data: Option<serde_json::Value>) -> Self {
        self.data = match data {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(value),
        };
        self
    }
}

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("empty IPC frame (0-byte payload)")]
    EmptyFrame,
    #[error("frame length {len} exceeds maximum allowed {max} bytes")]
    FrameTooLarge { len: usize, max: usize },
    #[error("invalid JSON payload: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Writes a little-endian `u32` length-prefixed UTF-8 JSON frame enforcing `max_bytes` in a
/// single buffered write followed by `flush()`.
pub fn write_frame<W: Write, T: Serialize>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), FrameError> {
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
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// Reads a little-endian `u32` length-prefixed UTF-8 JSON frame, checking `max_bytes` BEFORE
/// allocating and reading incrementally to prevent memory-amplification denial-of-service
/// attacks (TDD.md §5.2, §10.1).
pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<T, FrameError> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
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
    limited.read_to_end(&mut payload)?;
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

#[cfg(test)]
mod tests {
    use std::io::{BufWriter, Cursor};

    use super::*;

    #[test]
    fn client_request_distinguishes_omitted_vs_explicit_null_vs_value() {
        let omitted: ClientRequest =
            match serde_json::from_str(r#"{"args":["focus","left"],"stdin":""}"#) {
                Ok(v) => v,
                Err(e) => panic!("failed to decode omitted request: {e}"),
            };
        assert_eq!(omitted.window_id, FieldPresence::Omitted);
        assert_eq!(omitted.workspace, FieldPresence::Omitted);
        let serialized_omitted = serde_json::to_string(&omitted).ok();
        assert!(serialized_omitted.is_some());
        if let Some(json) = serialized_omitted {
            assert!(!json.contains("windowId"));
            assert!(!json.contains("workspace"));
        }

        let explicit_null: ClientRequest = match serde_json::from_str(
            r#"{"args":["focus","left"],"stdin":"","windowId":null,"workspace":null}"#,
        ) {
            Ok(v) => v,
            Err(e) => panic!("failed to decode null request: {e}"),
        };
        assert_eq!(explicit_null.window_id, FieldPresence::Null);
        assert_eq!(explicit_null.workspace, FieldPresence::Null);
        let canonical = ClientRequest::new(
            vec!["focus".to_owned(), "left".to_owned()],
            String::new(),
            None,
            None,
        );
        assert_eq!(canonical, explicit_null);
        let serialized_null = serde_json::to_string(&canonical).ok();
        assert!(serialized_null.is_some());
        if let Some(json) = serialized_null {
            assert!(json.contains("\"windowId\":null"));
            assert!(json.contains("\"workspace\":null"));
        }

        let populated: ClientRequest = match serde_json::from_str(
            r#"{"args":["focus","left"],"stdin":"","windowId":42,"workspace":"2","futureField":true}"#,
        ) {
            Ok(v) => v,
            Err(e) => panic!("failed to decode populated request: {e}"),
        };
        assert_eq!(populated.window_id, FieldPresence::Value(42));
        assert_eq!(populated.workspace, FieldPresence::Value("2".to_owned()));

        // Missing required `stdin` must be rejected (matches upstream `clientServer.swift`).
        assert!(serde_json::from_str::<ClientRequest>(r#"{"args":["focus","left"]}"#).is_err());
    }

    #[test]
    fn read_frame_rejects_oversize_empty_truncated_and_invalid_json_frames() {
        // 4 GiB header DoS rejected before allocation.
        let hostile_header = u32::MAX.to_le_bytes();
        let mut cursor = Cursor::new(hostile_header.as_slice());
        let err = read_frame::<_, ClientRequest>(&mut cursor, MAX_REQUEST_FRAME_BYTES);
        assert!(matches!(
            err,
            Err(FrameError::FrameTooLarge {
                len,
                max: MAX_REQUEST_FRAME_BYTES
            }) if len == u32::MAX as usize
        ));

        // 0-byte frame rejected as EmptyFrame.
        let zero_header = 0u32.to_le_bytes();
        let mut zero_cursor = Cursor::new(zero_header.as_slice());
        assert!(matches!(
            read_frame::<_, ClientRequest>(&mut zero_cursor, MAX_REQUEST_FRAME_BYTES),
            Err(FrameError::EmptyFrame)
        ));

        // 1 MiB header followed by immediate EOF returns UnexpectedEof without 1 MiB alloc.
        let max_u32 = u32::try_from(MAX_REQUEST_FRAME_BYTES).unwrap_or(u32::MAX);
        let eof_header = max_u32.to_le_bytes();
        let mut eof_cursor = Cursor::new(eof_header.as_slice());
        assert!(matches!(
            read_frame::<_, ClientRequest>(&mut eof_cursor, MAX_REQUEST_FRAME_BYTES),
            Err(FrameError::Io(ref e)) if e.kind() == io::ErrorKind::UnexpectedEof
        ));

        // Truncated 2-byte header returns UnexpectedEof.
        let mut short_hdr = Cursor::new([1u8, 2u8].as_slice());
        assert!(matches!(
            read_frame::<_, ClientRequest>(&mut short_hdr, MAX_REQUEST_FRAME_BYTES),
            Err(FrameError::Io(ref e)) if e.kind() == io::ErrorKind::UnexpectedEof
        ));

        // Invalid UTF-8 / JSON returns FrameError::Json.
        let mut bad_json = Vec::new();
        bad_json.extend_from_slice(&4u32.to_le_bytes());
        bad_json.extend_from_slice(&[0xFF, 0xFE, b'{', b'!']);
        let mut bad_cursor = Cursor::new(bad_json);
        assert!(matches!(
            read_frame::<_, ClientRequest>(&mut bad_cursor, MAX_REQUEST_FRAME_BYTES),
            Err(FrameError::Json(_))
        ));
    }

    #[test]
    fn exact_max_bytes_boundary_and_write_oversize_and_bufwriter_flush() {
        let req = ClientRequest::new(vec!["true".to_owned()], String::new(), None, None);
        let exact_len = serde_json::to_vec(&req).map_or(0, |v| v.len());
        assert!(exact_len > 0);

        // `write_frame` rejects max_bytes = exact_len - 1.
        let mut rejected_buf = Vec::new();
        assert!(matches!(
            write_frame(&mut rejected_buf, &req, exact_len - 1),
            Err(FrameError::FrameTooLarge { len, max }) if len == exact_len && max == exact_len - 1
        ));

        // Exact boundary succeeds and flushes through `BufWriter`.
        let mut backing = Vec::new();
        {
            let mut buffered = BufWriter::new(&mut backing);
            assert!(write_frame(&mut buffered, &req, exact_len).is_ok());
            // Because `write_frame` flushes, bytes are already visible even before drop.
            assert_eq!(buffered.buffer().len(), 0);
        }
        assert_eq!(backing.len(), 4 + exact_len);

        // `read_frame` accepts `exact_len` and rejects `exact_len - 1`.
        let mut ok_cursor = Cursor::new(backing.as_slice());
        assert_eq!(
            read_frame::<_, ClientRequest>(&mut ok_cursor, exact_len).ok(),
            Some(req)
        );
        let mut too_small_cursor = Cursor::new(backing.as_slice());
        assert!(matches!(
            read_frame::<_, ClientRequest>(&mut too_small_cursor, exact_len - 1),
            Err(FrameError::FrameTooLarge { len, max }) if len == exact_len && max == exact_len - 1
        ));
    }

    #[test]
    fn server_answer_round_trips_and_normalizes_json_null_data() {
        let with_obj = ServerAnswer::ok("ok\n", "0.1.0 dev")
            .with_data(Some(serde_json::json!({"workspace": "2"})));
        let mut wire = Vec::new();
        assert!(write_frame(&mut wire, &with_obj, MAX_RESPONSE_FRAME_BYTES).is_ok());
        let mut cursor = Cursor::new(wire);
        let decoded: Option<ServerAnswer> = read_frame(&mut cursor, MAX_RESPONSE_FRAME_BYTES).ok();
        assert_eq!(decoded, Some(with_obj));

        // Explicit `Value::Null` must be omitted from JSON and normalize to `None`.
        let raw_null_data = ServerAnswer {
            data: Some(serde_json::Value::Null),
            ..ServerAnswer::ok("", "0.1.0 dev")
        };
        let encoded = serde_json::to_string(&raw_null_data).ok();
        assert!(encoded.is_some());
        if let Some(json) = encoded {
            assert!(!json.contains("\"data\""));
        }
        let decoded_null: Option<ServerAnswer> = serde_json::from_str(
            r#"{"exitCode":0,"stdout":"","stderr":"","serverVersionAndHash":"0.1.0","data":null}"#,
        )
        .ok();
        assert_eq!(decoded_null.and_then(|a| a.data), None);
    }
}
