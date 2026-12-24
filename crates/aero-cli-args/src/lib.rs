#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Shared CLI argument types, embedded shell parser, formatters, workspace naming,
//! and exit codes (TDD.md §2, §5.1).

pub mod cmd;
pub mod format;
pub mod shell;

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;

pub use cmd::{
    BridgeTarget, CallbackKind, CardinalOrDfsArg, CmdArgs, CmdKind, ConfigQueryMode, DfsNextPrev,
    DirectionArg, FocusBoundariesActionArg, FocusBoundariesArg, FocusTargetArg, GapsTargetArg,
    InfixOperator,
    LayoutDescription, ListFormatSpec, MonitorDescription, MonitorIdFilter, MonitorTargetArg,
    MouseTarget, MoveBoundariesActionArg, NextPrev, ParsedCmd, ResizeDimensionArg, ResizeUnitsArg,
    ServerEventType, SplitArg, ToggleArg, VolumeAction, WorkspaceFilter, WorkspaceTarget,
    default_format_for, describe_shell_command_str, join_shell_args, parse_cmd_args,
    parse_monitor_description, parse_shell_commands, parse_shell_commands_with_description,
};
pub use format::{
    AeroObjKind, AppFormatVar, FormatError, FormatVar, InterToken, InterVar, MonitorFormatVar,
    PlainInterVar, Primitive, WindowFormatVar, WorkspaceFormatVar, available_inter_vars,
    format_rows, format_rows_json, parse_format_tokens, parse_single_format_var,
    raw_interpolation_tokens, validate_format_for_json,
};
pub use shell::{
    LexerToken, Location, MAX_COMMANDS_PER_TRANSACTION, MAX_RECURSIVE_EVAL_DEPTH,
    MAX_SHELL_AST_DEPTH, MAX_STDIN_LINES, Shell, TokenPayload, lex_and_parse_shell, lex_shell,
    parse_shell,
};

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
            .map_err(|bad| de::Error::custom(format!("invalid AeroGrid exit code: {bad}")))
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

    #[test]
    fn shell_lexer_and_parser_match_upstream_suite_and_enforce_safety_caps() {
        // Upstream ShellLexerTest & ShellParserTest parity
        assert_eq!(lex_and_parse_shell(""), Ok(Shell::Empty));
        assert_eq!(lex_and_parse_shell("   \t # comment"), Ok(Shell::Empty));
        assert_eq!(
            lex_and_parse_shell("test %{window-title} ~= 'Vim' && move-node-to-workspace 3"),
            Ok(Shell::And(vec![
                Shell::Cmd(vec![
                    "test".to_owned(),
                    "%{window-title}".to_owned(),
                    "~=".to_owned(),
                    "Vim".to_owned(),
                ]),
                Shell::Cmd(vec!["move-node-to-workspace".to_owned(), "3".to_owned()]),
            ]))
        );
        // Precedence: pipe > && > || > ;
        let ast = lex_and_parse_shell("a | b && c || d; e");
        assert_eq!(
            ast.as_ref()
                .map(|s| s.build_description(&|words: &Vec<String>| words.join(" "))),
            Ok("a | b && c || d; e".to_owned())
        );
        // Backslash line continuation with comment
        assert_eq!(
            lex_and_parse_shell("foo || \\ # comment\n bar"),
            Ok(Shell::Or(vec![
                Shell::Cmd(vec!["foo".to_owned()]),
                Shell::Cmd(vec!["bar".to_owned()]),
            ]))
        );
        // Upstream errors: unescaped newline, missing semicolon, quote spacing, subshell pipe, reserved char
        assert!(lex_and_parse_shell("foo\n && bar").is_err());
        assert!(lex_and_parse_shell("foo\nbar").is_err());
        assert!(lex_and_parse_shell("echo foo'bar'").is_err());
        assert!(lex_and_parse_shell("echo 'foo'bar").is_err());
        assert!(lex_and_parse_shell("echo \\#comment").is_err());
        assert!(lex_and_parse_shell("(foo) | bar").is_err());
        assert!(lex_and_parse_shell("echo $HOME").is_err());

        // Depth cap = 64 (TDD.md §5.1)
        let ok_nested = format!("{}true{}", "(".repeat(64), ")".repeat(64));
        assert!(lex_and_parse_shell(&ok_nested).is_ok());
        let too_deep = format!("{}true{}", "(".repeat(65), ")".repeat(65));
        assert!(lex_and_parse_shell(&too_deep).is_err());

        // Command count cap = 1024 (TDD.md §5.1)
        let too_many = vec!["true"; MAX_COMMANDS_PER_TRANSACTION + 1].join("; ");
        assert!(lex_and_parse_shell(&too_many).is_err());
    }

    #[test]
    fn cli_parser_read_only_allowlist_and_help_for_all_48_commands() {
        assert_eq!(CmdKind::ALL.len(), 48);

        for &kind in CmdKind::ALL {
            let expected_ro = matches!(
                kind,
                CmdKind::ListWindows
                    | CmdKind::ListWorkspaces
                    | CmdKind::ListMonitors
                    | CmdKind::ListApps
                    | CmdKind::ListModes
                    | CmdKind::Subscribe
                    | CmdKind::Config
            );
            assert_eq!(
                kind.is_allowed_in_read_only(),
                expected_ro,
                "read-only mismatch for {kind:?}"
            );
            assert_ne!(kind.help_text(), "");
        }
        assert!(!CmdKind::ListExecEnvVars.is_allowed_in_read_only());
        assert!(!CmdKind::TriggerBinding.is_allowed_in_read_only());
        assert!(!CmdKind::RunCallback.is_allowed_in_read_only());
        assert!(!CmdKind::Eval.is_allowed_in_read_only());
    }

    #[test]
    fn cli_parser_covers_aliases_edge_cases_and_exec_bypass() {
        assert!(matches!(
            parse_shell_commands("resize smart -50", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Resize {
                dimension: ResizeDimensionArg::Smart,
                units: ResizeUnitsArg::Subtract(50),
                ..
            }))
        ));
        assert!(matches!(
            parse_shell_commands("move-through left", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Move {
                direction: DirectionArg::Left,
                ..
            }))
        ));
        assert!(matches!(
            parse_shell_commands("move-workspace-to-display next", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::MoveWorkspaceToMonitor { .. }))
        ));
        assert!(matches!(
            parse_shell_commands("native-fullscreen on", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::MacosNativeFullscreen {
                toggle: ToggleArg::On,
                ..
            }))
        ));
        assert!(matches!(
            parse_shell_commands(
                "list-windows --monitor all --app-id org.mozilla.firefox",
                false,
                false
            ),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::ListWindows {
                app_bundle_id: Some(ref id),
                ..
            })) if id == "org.mozilla.firefox"
        ));
        assert!(matches!(
            parse_shell_commands("echo -- hello %{window-id}", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Echo { .. }))
        ));
        assert!(matches!(
            parse_shell_commands("echo hello", false, false),
            ParsedCmd::Failure { .. }
        ));
        assert!(matches!(
            parse_shell_commands("volume --no-gui set 42", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Volume {
                action: VolumeAction::Set(42),
                gui: false,
            }))
        ));
        assert!(matches!(
            parse_shell_commands("volume set 101", false, false),
            ParsedCmd::Failure { .. }
        ));
        assert!(matches!(
            parse_shell_commands("volume set -5", false, false),
            ParsedCmd::Failure { ref msg, .. } if msg.contains("-5 must be in range from 0 to 100")
        ));
        // `subscribe`, `recover-windows`, `install-bridge` are CLI commands, rejected in eval/config.
        assert!(matches!(
            parse_shell_commands("subscribe --all", true, true),
            ParsedCmd::Failure { ref msg, .. } if msg.contains("subscribe is not supported")
        ));
        assert!(matches!(
            parse_shell_commands("recover-windows", true, true),
            ParsedCmd::Failure { .. }
        ));
        assert!(matches!(
            parse_shell_commands("install-bridge gnome", true, true),
            ParsedCmd::Failure { .. }
        ));
    }

    #[test]
    fn cli_only_commands_and_eval_exec_bypass_parse_correctly() {
        let sub_argv: Vec<String> = [
            "subscribe",
            "--no-send-initial",
            "focus-changed",
            "mode-changed",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert!(matches!(
            parse_cmd_args(&sub_argv),
            ParsedCmd::Cmd(CmdArgs::Subscribe {
                send_initial: false,
                ..
            })
        ));
        let bridge_argv: Vec<String> = ["install-bridge", "--resolve-conflicts", "gnome"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert!(matches!(
            parse_cmd_args(&bridge_argv),
            ParsedCmd::Cmd(CmdArgs::InstallBridge {
                target: BridgeTarget::Gnome,
                resolve_conflicts: true,
            })
        ));
        assert!(matches!(
            parse_shell_commands("focus --help", false, false),
            ParsedCmd::Help(_)
        ));
        assert!(matches!(
            parse_shell_commands("eval 'true'", false, false),
            ParsedCmd::Failure { .. }
        ));
        assert!(matches!(
            parse_shell_commands("eval 'true'", false, true),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Eval { .. }))
        ));
        assert_eq!(
            parse_shell_commands("exec-and-forget echo $HOME | wc -l", true, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::ExecAndForget {
                command_line: " echo $HOME | wc -l".to_owned(),
            }))
        );
    }

    #[test]
    fn closed_windows_cache_and_disabled_allowlist_match_upstream_exact_sets() {
        let mut reset_count = 0usize;
        for &kind in CmdKind::ALL {
            let expected_reset = matches!(
                kind,
                CmdKind::Eval
                    | CmdKind::FlattenWorkspaceTree
                    | CmdKind::JoinWith
                    | CmdKind::Layout
                    | CmdKind::Move
                    | CmdKind::MoveNodeToMonitor
                    | CmdKind::MoveNodeToWorkspace
                    | CmdKind::MoveWorkspaceToMonitor
                    | CmdKind::Resize
                    | CmdKind::RunCallback
                    | CmdKind::Split
                    | CmdKind::SummonWorkspace
                    | CmdKind::Swap
            );
            assert_eq!(
                kind.should_reset_closed_windows_cache(),
                expected_reset,
                "cache reset mismatch for {kind:?}"
            );
            if expected_reset {
                reset_count += 1;
            }
            assert_eq!(
                kind.is_allowed_when_disabled(),
                matches!(kind, CmdKind::Enable | CmdKind::Subscribe)
            );
        }
        assert_eq!(reset_count, 13);
        assert!(!CmdKind::Close.should_reset_closed_windows_cache());
        assert!(!CmdKind::MacosNativeMinimize.should_reset_closed_windows_cache());
        assert!(!CmdKind::MacosNativeFullscreen.should_reset_closed_windows_cache());
    }

    #[test]
    fn upstream_bool_flag_no_syntax_and_list_json_format_provenance() {
        assert!(matches!(
            parse_shell_commands(
                "list-workspaces --monitor all --empty no --visible no",
                false,
                false
            ),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::ListWorkspaces {
                empty: Some(false),
                visible: Some(false),
                format: ListFormatSpec {
                    is_default: true,
                    ..
                },
                ..
            }))
        ));
        assert!(matches!(
            parse_shell_commands(
                "list-workspaces --monitor all --empty --visible",
                false,
                false
            ),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::ListWorkspaces {
                empty: Some(true),
                visible: Some(true),
                ..
            }))
        ));
        assert!(matches!(
            parse_shell_commands("list-monitors --focused no --mouse no", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::ListMonitors {
                focused: Some(false),
                mouse: Some(false),
                ..
            }))
        ));
        assert!(matches!(
            parse_shell_commands(
                "list-apps --macos-native-hidden no --format '' --json",
                false,
                false
            ),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::ListApps {
                macos_native_hidden: Some(false),
                format: ListFormatSpec {
                    is_default: true,
                    ..
                },
                json: true,
                ..
            }))
        ));
        // `--json` allows `%{newline}`, `%{tab}`, repeated vars, and space literals, but rejects `\t` literal.
        assert!(matches!(
            parse_shell_commands(
                "list-windows --all --format '%{window-id} %{window-id} %{newline} %{tab}' --json",
                false,
                false
            ),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::ListWindows {
                format: ListFormatSpec {
                    is_default: false,
                    ..
                },
                json: true,
                ..
            }))
        ));
        assert!(matches!(
            parse_shell_commands(
                "list-windows --all --format '%{window-id}\t%{app-name}' --json",
                false,
                false
            ),
            ParsedCmd::Failure { .. }
        ));
    }

    #[test]
    fn focus_layout_resize_monitor_and_trailing_double_dash_conflicts() {
        // Focus flag conflict matrix (`FocusCmdArgs.swift`)
        for bad in [
            "focus --window-id 1 --ignore-floating",
            "focus --window-id 1 --wrap-around",
            "focus --dfs-index 0 --ignore-floating",
            "focus --dfs-index 0 --fail-if-fullscreen",
            "focus dfs-next --fail-if-fullscreen",
            "focus dfs-prev --fail-if-macos-native-fullscreen",
            // Layout conflicts & legacy aliases
            "layout --workspace 2 tiles",
            "layout --fail-if-noop accordion tiling",
            // Resize strict unsigned digits
            "resize smart ++50",
            "resize smart --50",
            "resize smart +-50",
            // Empty monitor description
            "focus-monitor ''",
            // Trailing `--` rejected across all optional-double-dash commands
            "move-mouse --fail-if-noop window-force-center",
            "workspace next --",
            "move-node-to-workspace 1 --",
            "summon-workspace 1 --",
            "focus-monitor next --",
            "move-node-to-monitor next --",
            "move-workspace-to-monitor next --",
            "mode main --",
            "eval 'true' --",
            "trigger-binding --mode main alt-h --",
        ] {
            assert!(
                matches!(
                    parse_shell_commands(bad, false, true),
                    ParsedCmd::Failure { .. }
                ),
                "expected failure for `{bad}`"
            );
        }

        // Legacy layout aliases `list`, `h_list`, `v_list`
        assert!(matches!(
            parse_shell_commands("layout list h_list v_list", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Layout { ref toggle_between, .. }))
            if toggle_between == &[
                LayoutDescription::Tiles,
                LayoutDescription::HTiles,
                LayoutDescription::VTiles
            ]
        ));
        assert!(matches!(
            parse_shell_commands("layout --workspace 2 --root tiles", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Layout { root: true, .. }))
        ));
        assert!(parse_monitor_description("").is_err());
        assert!(parse_monitor_description("0").is_err());
        assert!(parse_monitor_description("-1").is_err());
        assert_eq!(
            parse_monitor_description("main"),
            Ok(MonitorDescription::Main)
        );
        assert_eq!(
            parse_monitor_description("2"),
            Ok(MonitorDescription::SequenceNumber(2))
        );
    }

    #[test]
    fn all_remaining_subcommands_parse_valid_invocations() {
        let valid_cmds = [
            "balance-sizes --workspace 1",
            "close --quit-if-last-window --window-id 42",
            "close-all-windows-but-current --quit-if-last-window",
            "config --get gaps --json",
            "config --major-keys",
            "config --all-keys",
            "config --config-path",
            "debug-windows --window-id 7",
            "enable --fail-if-noop on",
            "false",
            "flatten-workspace-tree --workspace 2",
            "focus-back-and-forth",
            "focus-monitor --wrap-around next",
            "fullscreen --no-outer-gaps --fail-if-noop on",
            "join-with --window-id 5 right",
            "list-exec-env-vars",
            "list-modes --current --json",
            "macos-native-minimize --window-id 3",
            "native-minimize",
            "mode -- main",
            "move --boundaries workspace --boundaries-action stop left",
            "move-mouse --fail-if-noop window-lazy-center",
            "move-node-to-monitor --focus-follows-window --wrap-around next",
            "move-node-to-workspace --no-stdin --wrap-around next",
            "move-workspace-to-monitor --workspace 1 next",
            "reload-config --no-gui --dry-run --warnings-as-errors",
            "run-callback --for-every-window on-window-detected",
            "split --window-id 9 opposite",
            "summon-workspace --fail-if-noop -- 1",
            "swap --swap-focus --wrap-around dfs-next",
            "test %{window-title} = ''",
            "test-not %{app-id} ~= 'foo'",
            "trigger-binding --mode main -- alt-h",
            "true",
            "workspace --auto-back-and-forth -- 1",
            "workspace-back-and-forth",
        ];
        for raw in valid_cmds {
            assert!(
                matches!(parse_shell_commands(raw, false, true), ParsedCmd::Cmd(_)),
                "expected success for `{raw}`, got {:?}",
                parse_shell_commands(raw, false, true)
            );
        }
    }

    #[test]
    fn snapshot_shell_ast_and_command_parsing() {
        let parsed = parse_shell_commands(
            "test %{app-id} = 'org.mozilla.firefox' && (layout floating; move-node-to-workspace 2) || workspace-back-and-forth",
            false,
            false,
        );
        let ParsedCmd::Cmd(ast) = parsed else {
            panic!("expected valid shell command AST, got {parsed:?}");
        };
        insta::assert_json_snapshot!("shell_ast_and_commands", ast);
    }

    #[test]
    fn fuzz_smoke_hostile_shell_and_format_inputs_never_panic() {
        let hostile = [
            "",
            "   ",
            "((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((true))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))",
            "'unterminated",
            "\"unterminated",
            "a\\#comment",
            "a\\b",
            "focus left | | focus right",
            "&& || ; ()",
            "exec-and-forget\0raw",
            "%{%{%{unclosed",
            "%%%{bad-var}%",
            "resize smart -99999999999999999999999",
            "focus --window-id 999999999999999999999999999",
            "test %{window-id} = %{window-title}",
        ];
        for input in hostile {
            let _ = lex_and_parse_shell(input);
            let _ = parse_shell_commands(input, true, true);
            let _ = parse_shell_commands(input, false, false);
            let _ = format::parse_format_tokens(input);
            let _ = parse_monitor_description(input);
        }
    }

    #[test]
    fn format_vars_table_alignment_and_json_validation_match_upstream() {
        let fmt = parse_format_tokens(
            "%{window-id}%{right-padding} | %{app-id}%{right-padding} | %{window-title}",
        );
        assert!(fmt.is_ok());
        let Ok(tokens) = fmt else {
            return;
        };
        // Custom format with `%{right-padding}` or non-space literals is rejected with `--json`.
        assert!(validate_format_for_json(&tokens).is_err());

        let rows = [
            (7i64, "org.test", "Short"),
            (1024i64, "com.example.long", "Main"),
        ];
        let lines = format_rows(&rows, &tokens, AeroObjKind::Window, |row, var| match var {
            FormatVar::Window(WindowFormatVar::WindowId) => Ok(Primitive::Int(row.0)),
            FormatVar::App(AppFormatVar::AppBundleId) => Ok(Primitive::String(row.1.to_owned())),
            FormatVar::Window(WindowFormatVar::WindowTitle) => {
                Ok(Primitive::String(row.2.to_owned()))
            }
            other => Err(FormatError::UnsupportedVar(other.as_str().to_owned())),
        });
        assert_eq!(
            lines,
            Ok(vec![
                "7    | org.test         | Short".to_owned(),
                "1024 | com.example.long | Main".to_owned(),
            ])
        );

        let json_fmt = parse_format_tokens("%{window-id} %{window-is-fullscreen} %{app-name}");
        assert!(json_fmt.is_ok());
        let Ok(jtoks) = json_fmt else {
            return;
        };
        assert!(validate_format_for_json(&jtoks).is_ok());
        let json = format_rows_json(
            &rows,
            &jtoks,
            AeroObjKind::Window,
            false,
            |row, var| match var {
                FormatVar::Window(WindowFormatVar::WindowId) => Ok(Primitive::Int(row.0)),
                FormatVar::Window(WindowFormatVar::WindowIsFullscreen) => {
                    Ok(Primitive::Bool(row.0 == 1024))
                }
                FormatVar::App(AppFormatVar::AppName) => Ok(Primitive::String(row.1.to_owned())),
                other => Err(FormatError::UnsupportedVar(other.as_str().to_owned())),
            },
        );
        assert_eq!(
            json,
            Ok(r#"[{"app-name":"org.test","window-id":7,"window-is-fullscreen":false},{"app-name":"com.example.long","window-id":1024,"window-is-fullscreen":true}]"#.to_owned())
        );
    }

    #[test]
    fn cli_parser_gaps_handles_signed_values_and_rejects_malformed_inputs() {
        assert_eq!(
            parse_shell_commands("gaps inner -5", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Gaps {
                target: GapsTargetArg::Inner,
                units: ResizeUnitsArg::Subtract(5),
            }))
        );
        assert_eq!(
            parse_shell_commands("gaps inner -0", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Gaps {
                target: GapsTargetArg::Inner,
                units: ResizeUnitsArg::Subtract(0),
            }))
        );
        assert_eq!(
            parse_shell_commands("gaps inner-horizontal +8", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Gaps {
                target: GapsTargetArg::InnerHorizontal,
                units: ResizeUnitsArg::Add(8),
            }))
        );
        assert_eq!(
            parse_shell_commands("gaps inner-vertical 12", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Gaps {
                target: GapsTargetArg::InnerVertical,
                units: ResizeUnitsArg::Set(12),
            }))
        );
        assert_eq!(
            parse_shell_commands("gaps all +5", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Gaps {
                target: GapsTargetArg::All,
                units: ResizeUnitsArg::Add(5),
            }))
        );
        assert_eq!(
            parse_shell_commands("gaps outer +5", false, false),
            ParsedCmd::Cmd(Shell::Cmd(CmdArgs::Gaps {
                target: GapsTargetArg::Outer,
                units: ResizeUnitsArg::Add(5),
            }))
        );
        for bad in [
            "gaps inner --5",
            "gaps inner ++5",
            "gaps inner +-5",
            "gaps inner",
            "gaps bogus +5",
            "gaps inner +5 extra",
        ] {
            assert!(
                matches!(
                    parse_shell_commands(bad, false, false),
                    ParsedCmd::Failure { .. }
                ),
                "expected failure for '{bad}'"
            );
        }
        assert!(!CmdKind::Gaps.is_allowed_in_read_only());
        assert!(!CmdKind::Gaps.is_allowed_when_disabled());
        assert!(!CmdKind::Gaps.should_reset_closed_windows_cache());
    }
}
