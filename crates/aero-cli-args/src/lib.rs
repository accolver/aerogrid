#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Shared CLI argument types, workspace naming, and exit codes (TDD.md §2, §5.1).

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;

/// Upstream `AeroSpace` exit-code contract (`ExitCode.swift`, TDD.md §5.1).
///
/// - `0`: success / conditional true / `--help` / `--version`
/// - `1`: conditional false (`test`, `test-not`, `false`)
/// - `2`: command failure or parse error
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum ExitCode {
    Success = 0,
    False = 1,
    Error = 2,
}

impl ExitCode {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

impl TryFrom<i32> for ExitCode {
    type Error = i32;

    fn try_from(value: i32) -> Result<Self, i32> {
        match value {
            0 => Ok(Self::Success),
            1 => Ok(Self::False),
            2 => Ok(Self::Error),
            other => Err(other),
        }
    }
}

impl Serialize for ExitCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i32(self.as_i32())
    }
}

impl<'de> Deserialize<'de> for ExitCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let code = i32::deserialize(deserializer)?;
        Self::try_from(code)
            .map_err(|bad| de::Error::custom(format!("invalid AeroSpace exit code: {bad}")))
    }
}

/// Reserved workspace names forbidden by upstream `WorkspaceName.parse` (TDD.md §5.1).
pub const RESERVED_WORKSPACE_NAMES: &[&str] = &[
    "focused",
    "non-focused",
    "visible",
    "invisible",
    "non-visible",
    "active",
    "non-active",
    "inactive",
    "back-and-forth",
    "back_and_forth",
    "previous",
    "prev",
    "next",
    "monitor",
    "workspace",
    "monitors",
    "workspaces",
    "all",
    "none",
    "mouse",
    "target",
];

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkspaceNameError {
    #[error("workspace name cannot be empty")]
    Empty,
    #[error("workspace name '{0}' cannot start with '-' or '_'")]
    InvalidPrefix(String),
    #[error("workspace name '{0}' cannot contain commas or whitespace")]
    InvalidCharacter(String),
    #[error("workspace name '{0}' is a reserved keyword")]
    Reserved(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Segment {
    /// Uses signed `i64` to match upstream `StringLogicalSegments.swift` (`Int($0)` on 64-bit).
    Number(i64),
    Text(String),
}

impl Ord for Segment {
    fn cmp(&self, other: &Self) -> Ordering {
        // Matches upstream `StringLogicalSegments`: numeric runs sort before text runs.
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.cmp(b),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Segment {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Validated workspace name ordered by upstream `StringLogicalSegments` natural sorting
/// (`"1" < "2" < "10" < "A"`, TDD.md §3.1).
#[derive(Debug, Clone, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct LogicalWorkspaceName {
    raw: String,
    segments: Vec<Segment>,
}

impl Serialize for LogicalWorkspaceName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl LogicalWorkspaceName {
    pub fn parse(raw: impl Into<String>) -> Result<Self, WorkspaceNameError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(WorkspaceNameError::Empty);
        }
        if raw.starts_with('-') || raw.starts_with('_') {
            return Err(WorkspaceNameError::InvalidPrefix(raw));
        }
        if raw.contains(',') || raw.chars().any(char::is_whitespace) {
            return Err(WorkspaceNameError::InvalidCharacter(raw));
        }
        if RESERVED_WORKSPACE_NAMES.contains(&raw.as_str()) {
            return Err(WorkspaceNameError::Reserved(raw));
        }
        let segments = split_logical_segments(&raw);
        Ok(Self { raw, segments })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

fn split_logical_segments(input: &str) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_digit() {
            let mut digits = String::new();
            while let Some(&d) = chars.peek() {
                if d.is_ascii_digit() {
                    digits.push(d);
                    chars.next();
                } else {
                    break;
                }
            }
            if let Ok(num) = digits.parse::<i64>() {
                segments.push(Segment::Number(num));
            } else {
                segments.push(Segment::Text(digits));
            }
        } else {
            let mut text = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_ascii_digit() {
                    break;
                }
                text.push(c);
                chars.next();
            }
            segments.push(Segment::Text(text));
        }
    }
    segments
}

impl PartialEq for LogicalWorkspaceName {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}

impl std::hash::Hash for LogicalWorkspaceName {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.raw.hash(state);
    }
}

impl Ord for LogicalWorkspaceName {
    fn cmp(&self, other: &Self) -> Ordering {
        self.segments
            .cmp(&other.segments)
            .then_with(|| self.raw.cmp(&other.raw))
    }
}

impl PartialOrd for LogicalWorkspaceName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for LogicalWorkspaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl TryFrom<String> for LogicalWorkspaceName {
    type Error = WorkspaceNameError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<LogicalWorkspaceName> for String {
    fn from(value: LogicalWorkspaceName) -> Self {
        value.raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_name_rejects_invalid_reserved_and_deserialized_garbage() {
        assert_eq!(
            LogicalWorkspaceName::parse(""),
            Err(WorkspaceNameError::Empty)
        );
        assert!(matches!(
            LogicalWorkspaceName::parse("-1"),
            Err(WorkspaceNameError::InvalidPrefix(_))
        ));
        assert!(matches!(
            LogicalWorkspaceName::parse("_ws"),
            Err(WorkspaceNameError::InvalidPrefix(_))
        ));
        for bad_char in ["a,b", "foo bar", "foo\tbar", "foo\nbar", "foo\u{00A0}bar"] {
            assert!(
                matches!(
                    LogicalWorkspaceName::parse(bad_char),
                    Err(WorkspaceNameError::InvalidCharacter(_))
                ),
                "expected InvalidCharacter for {bad_char:?}"
            );
        }
        for &reserved in RESERVED_WORKSPACE_NAMES {
            assert!(
                matches!(
                    LogicalWorkspaceName::parse(reserved),
                    Err(WorkspaceNameError::Reserved(_))
                ),
                "expected reserved rejection for '{reserved}'"
            );
        }

        // Case-sensitive reserved check & Unicode digits match upstream.
        assert!(LogicalWorkspaceName::parse("Focused").is_ok());
        assert!(LogicalWorkspaceName::parse("١").is_ok());

        // Serde validates through `TryFrom<String>` and round-trips valid names.
        assert!(serde_json::from_str::<LogicalWorkspaceName>("\"focused\"").is_err());
        assert!(serde_json::from_str::<LogicalWorkspaceName>("\"-bad\"").is_err());
        let valid: Result<LogicalWorkspaceName, _> = serde_json::from_str("\"10\"");
        assert_eq!(
            valid.as_ref().ok().map(LogicalWorkspaceName::as_str),
            Some("10")
        );
        assert_eq!(
            valid
                .ok()
                .and_then(|v| serde_json::to_string(&v).ok())
                .as_deref(),
            Some("\"10\"")
        );
    }

    #[test]
    fn workspace_names_sort_naturally_like_upstream() {
        let mut names: Vec<LogicalWorkspaceName> = ["10", "2", "1", "01", "A", "a10", "a2", "B"]
            .into_iter()
            .filter_map(|s| LogicalWorkspaceName::parse(s).ok())
            .collect();
        names.sort();
        let ordered: Vec<&str> = names.iter().map(LogicalWorkspaceName::as_str).collect();
        assert_eq!(ordered, vec!["01", "1", "2", "10", "A", "B", "a2", "a10"]);

        // Above i64::MAX overflows to text segment, matching upstream `StringLogicalSegments.swift`.
        let bang = LogicalWorkspaceName::parse("!").ok();
        let huge = LogicalWorkspaceName::parse("9223372036854775808").ok();
        assert!(bang.is_some() && huge.is_some());
        if let (Some(bang), Some(huge)) = (bang, huge) {
            assert!(bang < huge);
        }
    }

    #[test]
    fn exit_codes_match_upstream_contract_and_integer_serde() {
        assert_eq!(ExitCode::Success.as_i32(), 0);
        assert_eq!(ExitCode::False.as_i32(), 1);
        assert_eq!(ExitCode::Error.as_i32(), 2);

        for (code, expected_json) in [
            (ExitCode::Success, "0"),
            (ExitCode::False, "1"),
            (ExitCode::Error, "2"),
        ] {
            let encoded = serde_json::to_string(&code).ok();
            assert_eq!(encoded.as_deref(), Some(expected_json));
            let decoded: Result<ExitCode, _> = serde_json::from_str(expected_json);
            assert_eq!(decoded.ok(), Some(code));
        }

        assert!(serde_json::from_str::<ExitCode>("3").is_err());
        assert!(serde_json::from_str::<ExitCode>("-1").is_err());
        assert!(serde_json::from_str::<ExitCode>("\"Success\"").is_err());
    }
}
