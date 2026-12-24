//! Complete CLI subcommand ASTs (`45` upstream + `2` operational commands + aliases),
//! `--read-only` allowlist, help text, and shell-to-command compilation (TDD.md §5.1).

mod parsers;

use serde::{Deserialize, Serialize};

use crate::format::{
    AeroObjKind, AppFormatVar, FormatVar, InterToken, InterVar, MonitorFormatVar, PlainInterVar,
    WindowFormatVar, WorkspaceFormatVar,
};
use crate::shell::{Shell, lex_and_parse_shell};
use crate::{ExitCode, LogicalWorkspaceName};

pub use parsers::{parse_cmd_args, parse_monitor_description};

/// All 45 upstream `AeroSpace` subcommands plus 3 operational/runtime commands (`TDD.md §5.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CmdKind {
    // Tree & Layout (11)
    Focus,
    FocusBackAndForth,
    Move,
    JoinWith,
    Split,
    Swap,
    Layout,
    Resize,
    Gaps,
    BalanceSizes,
    FlattenWorkspaceTree,
    // Workspace & Monitor (7)
    Workspace,
    WorkspaceBackAndForth,
    SummonWorkspace,
    MoveNodeToWorkspace,
    FocusMonitor,
    MoveNodeToMonitor,
    MoveWorkspaceToMonitor,
    // Window & Input (7)
    Fullscreen,
    Close,
    CloseAllWindowsButCurrent,
    MoveMouse,
    MacosNativeFullscreen,
    MacosNativeMinimize,
    Volume,
    // Inspection & Formatting (8)
    ListWindows,
    ListWorkspaces,
    ListMonitors,
    ListApps,
    ListModes,
    ListExecEnvVars,
    Config,
    DebugWindows,
    // Control, Scripting & Events (13)
    Mode,
    Enable,
    ReloadConfig,
    Subscribe,
    Eval,
    Test,
    TestNot,
    True,
    False,
    Echo,
    RunCallback,
    TriggerBinding,
    ExecAndForget,
    // Operations (2)
    RecoverWindows,
    InstallBridge,
}

impl CmdKind {
    pub const ALL: &'static [Self] = &[
        Self::BalanceSizes,
        Self::Close,
        Self::CloseAllWindowsButCurrent,
        Self::Config,
        Self::DebugWindows,
        Self::Echo,
        Self::Enable,
        Self::Eval,
        Self::ExecAndForget,
        Self::False,
        Self::FlattenWorkspaceTree,
        Self::Focus,
        Self::FocusBackAndForth,
        Self::FocusMonitor,
        Self::Fullscreen,
        Self::Gaps,
        Self::InstallBridge,
        Self::JoinWith,
        Self::Layout,
        Self::ListApps,
        Self::ListExecEnvVars,
        Self::ListModes,
        Self::ListMonitors,
        Self::ListWindows,
        Self::ListWorkspaces,
        Self::MacosNativeFullscreen,
        Self::MacosNativeMinimize,
        Self::Mode,
        Self::Move,
        Self::MoveMouse,
        Self::MoveNodeToMonitor,
        Self::MoveNodeToWorkspace,
        Self::MoveWorkspaceToMonitor,
        Self::RecoverWindows,
        Self::ReloadConfig,
        Self::Resize,
        Self::RunCallback,
        Self::Split,
        Self::Subscribe,
        Self::SummonWorkspace,
        Self::Swap,
        Self::Test,
        Self::TestNot,
        Self::TriggerBinding,
        Self::True,
        Self::Volume,
        Self::Workspace,
        Self::WorkspaceBackAndForth,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BalanceSizes => "balance-sizes",
            Self::Close => "close",
            Self::CloseAllWindowsButCurrent => "close-all-windows-but-current",
            Self::Config => "config",
            Self::DebugWindows => "debug-windows",
            Self::Echo => "echo",
            Self::Enable => "enable",
            Self::Eval => "eval",
            Self::ExecAndForget => "exec-and-forget",
            Self::False => "false",
            Self::FlattenWorkspaceTree => "flatten-workspace-tree",
            Self::Focus => "focus",
            Self::FocusBackAndForth => "focus-back-and-forth",
            Self::FocusMonitor => "focus-monitor",
            Self::Fullscreen => "fullscreen",
            Self::Gaps => "gaps",
            Self::InstallBridge => "install-bridge",
            Self::JoinWith => "join-with",
            Self::Layout => "layout",
            Self::ListApps => "list-apps",
            Self::ListExecEnvVars => "list-exec-env-vars",
            Self::ListModes => "list-modes",
            Self::ListMonitors => "list-monitors",
            Self::ListWindows => "list-windows",
            Self::ListWorkspaces => "list-workspaces",
            Self::MacosNativeFullscreen => "macos-native-fullscreen",
            Self::MacosNativeMinimize => "macos-native-minimize",
            Self::Mode => "mode",
            Self::Move => "move",
            Self::MoveMouse => "move-mouse",
            Self::MoveNodeToMonitor => "move-node-to-monitor",
            Self::MoveNodeToWorkspace => "move-node-to-workspace",
            Self::MoveWorkspaceToMonitor => "move-workspace-to-monitor",
            Self::RecoverWindows => "recover-windows",
            Self::ReloadConfig => "reload-config",
            Self::Resize => "resize",
            Self::RunCallback => "run-callback",
            Self::Split => "split",
            Self::Subscribe => "subscribe",
            Self::SummonWorkspace => "summon-workspace",
            Self::Swap => "swap",
            Self::Test => "test",
            Self::TestNot => "test-not",
            Self::TriggerBinding => "trigger-binding",
            Self::True => "true",
            Self::Volume => "volume",
            Self::Workspace => "workspace",
            Self::WorkspaceBackAndForth => "workspace-back-and-forth",
        }
    }

    /// Parses canonical subcommand names, deprecated upstream aliases, and cross-OS aliases.
    pub fn parse_cli_subcommand(raw: &str) -> Option<Self> {
        match raw {
            "balance-sizes" => Some(Self::BalanceSizes),
            "close" => Some(Self::Close),
            "close-all-windows-but-current" => Some(Self::CloseAllWindowsButCurrent),
            "config" => Some(Self::Config),
            "debug-windows" => Some(Self::DebugWindows),
            "echo" => Some(Self::Echo),
            "enable" => Some(Self::Enable),
            "eval" => Some(Self::Eval),
            "false" => Some(Self::False),
            "flatten-workspace-tree" => Some(Self::FlattenWorkspaceTree),
            "focus" => Some(Self::Focus),
            "focus-back-and-forth" => Some(Self::FocusBackAndForth),
            "focus-monitor" => Some(Self::FocusMonitor),
            "fullscreen" => Some(Self::Fullscreen),
            "gaps" => Some(Self::Gaps),
            "install-bridge" => Some(Self::InstallBridge),
            "join-with" => Some(Self::JoinWith),
            "layout" => Some(Self::Layout),
            "list-apps" => Some(Self::ListApps),
            "list-exec-env-vars" => Some(Self::ListExecEnvVars),
            "list-modes" => Some(Self::ListModes),
            "list-monitors" => Some(Self::ListMonitors),
            "list-windows" => Some(Self::ListWindows),
            "list-workspaces" => Some(Self::ListWorkspaces),
            "macos-native-fullscreen" | "native-fullscreen" => Some(Self::MacosNativeFullscreen),
            "macos-native-minimize" | "native-minimize" => Some(Self::MacosNativeMinimize),
            "mode" => Some(Self::Mode),
            "move" | "move-through" => Some(Self::Move),
            "move-mouse" => Some(Self::MoveMouse),
            "move-node-to-monitor" => Some(Self::MoveNodeToMonitor),
            "move-node-to-workspace" => Some(Self::MoveNodeToWorkspace),
            "move-workspace-to-monitor" | "move-workspace-to-display" => {
                Some(Self::MoveWorkspaceToMonitor)
            }
            "recover-windows" => Some(Self::RecoverWindows),
            "reload-config" => Some(Self::ReloadConfig),
            "resize" => Some(Self::Resize),
            "run-callback" => Some(Self::RunCallback),
            "split" => Some(Self::Split),
            "subscribe" => Some(Self::Subscribe),
            "summon-workspace" => Some(Self::SummonWorkspace),
            "swap" => Some(Self::Swap),
            "test" => Some(Self::Test),
            "test-not" => Some(Self::TestNot),
            "trigger-binding" => Some(Self::TriggerBinding),
            "true" => Some(Self::True),
            "volume" => Some(Self::Volume),
            "workspace" => Some(Self::Workspace),
            "workspace-back-and-forth" => Some(Self::WorkspaceBackAndForth),
            _ => None,
        }
    }

    /// Strict `--read-only` daemon allowlist (`TDD.md §5.1`, `AGENTS.md §4`).
    ///
    /// Explicitly forbids `list-exec-env-vars`, `trigger-binding`, `run-callback`,
    /// `reload-config`, `eval`, and all state mutations.
    pub const fn is_allowed_in_read_only(self) -> bool {
        matches!(
            self,
            Self::ListWindows
                | Self::ListWorkspaces
                | Self::ListMonitors
                | Self::ListApps
                | Self::ListModes
                | Self::Subscribe
                | Self::Config
        )
    }

    /// True iff this command is permitted while the daemon is disabled (`enable off`, TDD §5.1).
    pub const fn is_allowed_when_disabled(self) -> bool {
        matches!(self, Self::Enable | Self::Subscribe)
    }

    /// True iff executing this command clears proactive `closed_windows_cache`
    /// (exact 13 upstream `AeroSpace` commands in `a35cf19`).
    pub const fn should_reset_closed_windows_cache(self) -> bool {
        matches!(
            self,
            Self::Eval
                | Self::FlattenWorkspaceTree
                | Self::JoinWith
                | Self::Layout
                | Self::Move
                | Self::MoveNodeToMonitor
                | Self::MoveNodeToWorkspace
                | Self::MoveWorkspaceToMonitor
                | Self::Resize
                | Self::RunCallback
                | Self::Split
                | Self::SummonWorkspace
                | Self::Swap
        )
    }

    /// Concise single-line usage help text returned for `<subcommand> --help` (exit `0`).
    pub const fn help_text(self) -> &'static str {
        match self {
            Self::BalanceSizes => "USAGE: aerogrid balance-sizes [--workspace <workspace>]",
            Self::Close => {
                "USAGE: aerogrid close [--quit-if-last-window] [--window-id <window-id>]"
            }
            Self::CloseAllWindowsButCurrent => {
                "USAGE: aerogrid close-all-windows-but-current [--quit-if-last-window]"
            }
            Self::Config => {
                "USAGE: aerogrid config (--get <name> [--json] [--keys] | --major-keys | --all-keys | --config-path)"
            }
            Self::DebugWindows => "USAGE: aerogrid debug-windows [--window-id <window-id>]",
            Self::Echo => {
                "USAGE: aerogrid echo [--stderr] [--window-id <window-id>] -- <string>..."
            }
            Self::Enable => "USAGE: aerogrid enable [--fail-if-noop] (on|off|toggle)",
            Self::Eval => "USAGE: aerogrid eval [--stdin] [--] <aerogrid-shell-expr>",
            Self::ExecAndForget => "USAGE: exec-and-forget <shell-command> (config-only)",
            Self::False => "USAGE: aerogrid false",
            Self::FlattenWorkspaceTree => {
                "USAGE: aerogrid flatten-workspace-tree [--workspace <workspace>]"
            }
            Self::Focus => {
                "USAGE: aerogrid focus [--ignore-floating] [--boundaries <boundary>] [--boundaries-action <action>] [--wrap-around] [--fail-if-fullscreen] [--fail-if-macos-native-fullscreen] (left|down|up|right|dfs-next|dfs-prev | --window-id <id> | --dfs-index <index>)"
            }
            Self::FocusBackAndForth => "USAGE: aerogrid focus-back-and-forth",
            Self::FocusMonitor => {
                "USAGE: aerogrid focus-monitor [--wrap-around] [--] (left|down|up|right|next|prev|<monitor-pattern>...)"
            }
            Self::Fullscreen => {
                "USAGE: aerogrid fullscreen [--no-outer-gaps] [--fail-if-noop] [--window-id <window-id>] [on|off]"
            }
            Self::Gaps => {
                "USAGE: aerogrid gaps (all|inner|inner-horizontal|inner-vertical|outer) [+|-]<number>"
            }
            Self::InstallBridge => {
                "USAGE: aerogrid install-bridge [--resolve-conflicts] (gnome|kde)"
            }
            Self::JoinWith => {
                "USAGE: aerogrid join-with [--window-id <window-id>] (left|down|up|right)"
            }
            Self::Layout => {
                "USAGE: aerogrid layout [--window-id <id> | --workspace <ws>] [--root] [--fail-if-noop] [--for-next-detected-window] <layout>..."
            }
            Self::ListApps => {
                "USAGE: aerogrid list-apps [--macos-native-hidden [no]] [--format <fmt> | --count] [--json]"
            }
            Self::ListExecEnvVars => "USAGE: aerogrid list-exec-env-vars",
            Self::ListModes => "USAGE: aerogrid list-modes [--current | --count] [--json]",
            Self::ListMonitors => {
                "USAGE: aerogrid list-monitors [--focused [no]] [--mouse [no]] [--format <fmt> | --count] [--json]"
            }
            Self::ListWindows => {
                "USAGE: aerogrid list-windows (--all | --focused | --monitor <m>... | --workspace <ws>...) [--pid <pid>] [--app-bundle-id|--app-id <id>] [--format <fmt> | --count] [--json]"
            }
            Self::ListWorkspaces => {
                "USAGE: aerogrid list-workspaces (--all | --focused | --monitor <m>...) [--visible [no]] [--empty [no]] [--format <fmt> | --count] [--json]"
            }
            other => other.help_text_secondary(),
        }
    }

    const fn help_text_secondary(self) -> &'static str {
        match self {
            Self::MacosNativeFullscreen => {
                "USAGE: aerogrid macos-native-fullscreen [--fail-if-noop] [--window-id <window-id>] [on|off]"
            }
            Self::MacosNativeMinimize => {
                "USAGE: aerogrid macos-native-minimize [--window-id <window-id>]"
            }
            Self::Mode => "USAGE: aerogrid mode [--] <binding-mode>",
            Self::Move => {
                "USAGE: aerogrid move [--window-id <id>] [--boundaries <boundary>] [--boundaries-action <action>] [--fail-if-fullscreen] [--fail-if-macos-native-fullscreen] (left|down|up|right)"
            }
            Self::MoveMouse => {
                "USAGE: aerogrid move-mouse [--fail-if-noop] (monitor-lazy-center|monitor-force-center|window-lazy-center|window-force-center)"
            }
            Self::MoveNodeToMonitor => {
                "USAGE: aerogrid move-node-to-monitor [--wrap-around] [--window-id <id>] [--focus-follows-window] [--fail-if-noop] [--] (left|down|up|right|next|prev|<monitor-pattern>...)"
            }
            Self::MoveNodeToWorkspace => {
                "USAGE: aerogrid move-node-to-workspace [--wrap-around] [--fail-if-noop] [--window-id <id>] [--focus-follows-window] [--stdin|--no-stdin] [--] (<workspace>|next|prev)"
            }
            Self::MoveWorkspaceToMonitor => {
                "USAGE: aerogrid move-workspace-to-monitor [--wrap-around] [--workspace <ws>] [--] (left|down|up|right|next|prev|<monitor-pattern>...)"
            }
            Self::RecoverWindows => "USAGE: aerogrid recover-windows",
            Self::ReloadConfig => {
                "USAGE: aerogrid reload-config [--no-gui] [--dry-run] [--warnings-as-errors]"
            }
            Self::Resize => {
                "USAGE: aerogrid resize [--window-id <window-id>] (smart|smart-opposite|width|height) [+|-]<number>"
            }
            Self::RunCallback => {
                "USAGE: aerogrid run-callback [--for-every-window | --window-id <id>] (on-window-detected|on-focus-changed|on-focused-monitor-changed)"
            }
            Self::Split => {
                "USAGE: aerogrid split [--window-id <window-id>] (horizontal|vertical|opposite)"
            }
            Self::Subscribe => "USAGE: aerogrid subscribe [--no-send-initial] (--all | <event>...)",
            Self::SummonWorkspace => {
                "USAGE: aerogrid summon-workspace [--fail-if-noop] [--] <workspace>"
            }
            Self::Swap => {
                "USAGE: aerogrid swap [--swap-focus] [--wrap-around] [--window-id <id>] (left|down|up|right|dfs-next|dfs-prev)"
            }
            Self::Test => "USAGE: aerogrid test <lhs> (=|~=) <rhs>",
            Self::TestNot => "USAGE: aerogrid test-not <lhs> (=|~=) <rhs>",
            Self::TriggerBinding => {
                "USAGE: aerogrid trigger-binding --mode <mode-id> [--] <binding>"
            }
            Self::True => "USAGE: aerogrid true",
            Self::Volume => {
                "USAGE: aerogrid volume [--no-gui] (up|down|mute-toggle|mute-on|mute-off|set <0..=100>)"
            }
            Self::Workspace => {
                "USAGE: aerogrid workspace [--auto-back-and-forth] [--wrap-around] [--fail-if-noop] [--stdin|--no-stdin] [--] (<workspace>|next|prev)"
            }
            Self::WorkspaceBackAndForth => "USAGE: aerogrid workspace-back-and-forth",
            _ => "",
        }
    }
}

/// Result of parsing CLI arguments or config command strings (`ParsedCmd.swift`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCmd<T> {
    Cmd(T),
    Help(String),
    Failure { msg: String, exit_code: ExitCode },
}

impl<T> ParsedCmd<T> {
    pub fn fail(msg: impl Into<String>) -> Self {
        Self::Failure {
            msg: msg.into(),
            exit_code: ExitCode::Error,
        }
    }

    pub fn map<R>(self, f: impl FnOnce(T) -> R) -> ParsedCmd<R> {
        match self {
            Self::Cmd(v) => ParsedCmd::Cmd(f(v)),
            Self::Help(h) => ParsedCmd::Help(h),
            Self::Failure { msg, exit_code } => ParsedCmd::Failure { msg, exit_code },
        }
    }

    pub fn into_result(self) -> Result<T, String> {
        match self {
            Self::Cmd(v) => Ok(v),
            Self::Help(h) => Err(h),
            Self::Failure { msg, .. } => Err(msg),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DirectionArg {
    Left,
    Down,
    Up,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DfsNextPrev {
    DfsNext,
    DfsPrev,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CardinalOrDfsArg {
    Direction(DirectionArg),
    Dfs(DfsNextPrev),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NextPrev {
    Next,
    Prev,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ToggleArg {
    On,
    Off,
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FocusBoundariesArg {
    Workspace,
    AllMonitorsOuterFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FocusBoundariesActionArg {
    Stop,
    Fail,
    WrapAroundTheWorkspace,
    WrapAroundAllMonitors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MoveBoundariesActionArg {
    Stop,
    Fail,
    CreateImplicitContainer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FocusTargetArg {
    Direction(DirectionArg),
    DfsRelative(DfsNextPrev),
    DfsIndex(u32),
    WindowId(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayoutDescription {
    Accordion,
    Tiles,
    Horizontal,
    Vertical,
    HAccordion,
    VAccordion,
    HTiles,
    VTiles,
    Tiling,
    Floating,
}

impl LayoutDescription {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "accordion" => Some(Self::Accordion),
            "tiles" | "list" => Some(Self::Tiles),
            "horizontal" => Some(Self::Horizontal),
            "vertical" => Some(Self::Vertical),
            "h_accordion" => Some(Self::HAccordion),
            "v_accordion" => Some(Self::VAccordion),
            "h_tiles" | "h_list" => Some(Self::HTiles),
            "v_tiles" | "v_list" => Some(Self::VTiles),
            "tiling" => Some(Self::Tiling),
            "floating" => Some(Self::Floating),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SplitArg {
    Horizontal,
    Vertical,
    Opposite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResizeDimensionArg {
    Width,
    Height,
    Smart,
    SmartOpposite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResizeUnitsArg {
    Set(u32),
    Add(u32),
    Subtract(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GapsTargetArg {
    All,
    Inner,
    InnerHorizontal,
    InnerVertical,
    Outer,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkspaceTarget {
    Relative(NextPrev),
    Direct(LogicalWorkspaceName),
}

impl WorkspaceTarget {
    pub const fn is_relative(&self) -> bool {
        matches!(self, Self::Relative(_))
    }

    pub fn workspace_name(&self) -> Option<&LogicalWorkspaceName> {
        match self {
            Self::Direct(name) => Some(name),
            Self::Relative(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkspaceFilter {
    Focused,
    Visible,
    Name(LogicalWorkspaceName),
}

/// Monitor matcher used in CLI commands, `[gaps]`, and `workspace-to-monitor-force-assignment`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MonitorDescription {
    Main,
    Secondary,
    SequenceNumber(u32), // 1-based index
    Pattern(String),     // case-insensitive regex source
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MonitorIdFilter {
    All,
    Focused,
    Mouse,
    Index(u32), // 1-based monitor ID
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MonitorTargetArg {
    Direction(DirectionArg),
    Relative(NextPrev),
    Patterns(Vec<MonitorDescription>),
}

impl MonitorTargetArg {
    pub const fn is_patterns(&self) -> bool {
        matches!(self, Self::Patterns(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseTarget {
    MonitorLazyCenter,
    MonitorForceCenter,
    WindowLazyCenter,
    WindowForceCenter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VolumeAction {
    Up,
    Down,
    MuteToggle,
    MuteOn,
    MuteOff,
    Set(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CallbackKind {
    OnWindowDetected,
    OnFocusChanged,
    OnFocusedMonitorChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ServerEventType {
    FocusChanged,
    FocusedMonitorChanged,
    FocusedWorkspaceChanged,
    ModeChanged,
    WindowDetected,
    BindingTriggered,
}

impl ServerEventType {
    pub const ALL: &'static [Self] = &[
        Self::FocusChanged,
        Self::FocusedMonitorChanged,
        Self::FocusedWorkspaceChanged,
        Self::ModeChanged,
        Self::WindowDetected,
        Self::BindingTriggered,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FocusChanged => "focus-changed",
            Self::FocusedMonitorChanged => "focused-monitor-changed",
            Self::FocusedWorkspaceChanged => "focused-workspace-changed",
            Self::ModeChanged => "mode-changed",
            Self::WindowDetected => "window-detected",
            Self::BindingTriggered => "binding-triggered",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "focus-changed" => Some(Self::FocusChanged),
            "focused-monitor-changed" => Some(Self::FocusedMonitorChanged),
            "focused-workspace-changed" => Some(Self::FocusedWorkspaceChanged),
            "mode-changed" => Some(Self::ModeChanged),
            "window-detected" => Some(Self::WindowDetected),
            "binding-triggered" => Some(Self::BindingTriggered),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InfixOperator {
    Equals,
    MatchesRegex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BridgeTarget {
    Gnome,
    Kde,
}

/// Resolved `--format` template preserving whether it came from the default format or `--format`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListFormatSpec {
    pub tokens: Vec<InterToken<InterVar>>,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigQueryMode {
    GetKey { key: String, json: bool, keys: bool },
    MajorKeys,
    AllKeys,
    ConfigPath,
}

/// Complete typed AST covering all 45 upstream + 2 operational commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CmdArgs {
    BalanceSizes {
        workspace: Option<LogicalWorkspaceName>,
    },
    Close {
        quit_if_last_window: bool,
        window_id: Option<u64>,
    },
    CloseAllWindowsButCurrent {
        quit_if_last_window: bool,
    },
    Config {
        mode: ConfigQueryMode,
    },
    DebugWindows {
        window_id: Option<u64>,
    },
    Echo {
        is_stderr: bool,
        window_id: Option<u64>,
        args: Vec<Vec<InterToken<InterVar>>>,
    },
    Enable {
        target_state: ToggleArg,
        fail_if_noop: bool,
    },
    Eval {
        use_stdin: bool,
        shell_expr: String,
    },
    ExecAndForget {
        command_line: String,
    },
    False,
    FlattenWorkspaceTree {
        workspace: Option<LogicalWorkspaceName>,
    },
    Focus {
        target: FocusTargetArg,
        ignore_floating: bool,
        boundaries: FocusBoundariesArg,
        boundaries_action: FocusBoundariesActionArg,
        fail_if_fullscreen: bool,
        fail_if_macos_native_fullscreen: bool,
    },
    FocusBackAndForth,
    FocusMonitor {
        target: MonitorTargetArg,
        wrap_around: bool,
    },
    Fullscreen {
        toggle: ToggleArg,
        no_outer_gaps: bool,
        fail_if_noop: bool,
        window_id: Option<u64>,
    },
    Gaps {
        target: GapsTargetArg,
        units: ResizeUnitsArg,
    },
    InstallBridge {
        target: BridgeTarget,
        resolve_conflicts: bool,
    },
    JoinWith {
        direction: DirectionArg,
        window_id: Option<u64>,
    },
    Layout {
        toggle_between: Vec<LayoutDescription>,
        window_id: Option<u64>,
        workspace: Option<LogicalWorkspaceName>,
        root: bool,
        fail_if_noop: bool,
        for_next_detected_window: bool,
    },
    ListApps {
        macos_native_hidden: Option<bool>,
        format: ListFormatSpec,
        output_only_count: bool,
        json: bool,
    },
    ListExecEnvVars,
    ListModes {
        current: bool,
        output_only_count: bool,
        json: bool,
    },
    ListMonitors {
        focused: Option<bool>,
        mouse: Option<bool>,
        format: ListFormatSpec,
        output_only_count: bool,
        json: bool,
    },
    ListWindows {
        monitors: Vec<MonitorIdFilter>,
        focused: bool,
        workspaces: Vec<WorkspaceFilter>,
        pid: Option<i32>,
        app_bundle_id: Option<String>,
        format: ListFormatSpec,
        output_only_count: bool,
        json: bool,
    },
    ListWorkspaces {
        on_monitors: Vec<MonitorIdFilter>,
        visible: Option<bool>,
        empty: Option<bool>,
        format: ListFormatSpec,
        output_only_count: bool,
        json: bool,
    },
    MacosNativeFullscreen {
        toggle: ToggleArg,
        fail_if_noop: bool,
        window_id: Option<u64>,
    },
    MacosNativeMinimize {
        window_id: Option<u64>,
    },
    Mode {
        target_mode: String,
    },
    Move {
        direction: DirectionArg,
        window_id: Option<u64>,
        boundaries: FocusBoundariesArg,
        boundaries_action: MoveBoundariesActionArg,
        fail_if_fullscreen: bool,
        fail_if_macos_native_fullscreen: bool,
    },
    MoveMouse {
        target: MouseTarget,
        fail_if_noop: bool,
    },
    MoveNodeToMonitor {
        target: MonitorTargetArg,
        wrap_around: bool,
        window_id: Option<u64>,
        focus_follows_window: bool,
        fail_if_noop: bool,
    },
    MoveNodeToWorkspace {
        target: WorkspaceTarget,
        wrap_around: bool,
        fail_if_noop: bool,
        window_id: Option<u64>,
        focus_follows_window: bool,
        explicit_stdin: Option<bool>,
    },
    MoveWorkspaceToMonitor {
        target: MonitorTargetArg,
        wrap_around: bool,
        workspace: Option<LogicalWorkspaceName>,
    },
    RecoverWindows,
    ReloadConfig {
        no_gui: bool,
        dry_run: bool,
        warnings_as_errors: bool,
    },
    Resize {
        dimension: ResizeDimensionArg,
        units: ResizeUnitsArg,
        window_id: Option<u64>,
    },
    RunCallback {
        callback: CallbackKind,
        for_every_window: bool,
        window_id: Option<u64>,
    },
    Split {
        arg: SplitArg,
        window_id: Option<u64>,
    },
    Subscribe {
        events: Vec<ServerEventType>,
        send_initial: bool,
    },
    SummonWorkspace {
        target: LogicalWorkspaceName,
        fail_if_noop: bool,
    },
    Swap {
        target: CardinalOrDfsArg,
        swap_focus: bool,
        wrap_around: bool,
        window_id: Option<u64>,
    },
    Test {
        lhs: FormatVar,
        op: InfixOperator,
        rhs: String,
    },
    TestNot {
        lhs: FormatVar,
        op: InfixOperator,
        rhs: String,
    },
    TriggerBinding {
        mode: String,
        binding: String,
    },
    True,
    Volume {
        action: VolumeAction,
        gui: bool,
    },
    Workspace {
        target: WorkspaceTarget,
        auto_back_and_forth: bool,
        wrap_around: bool,
        fail_if_noop: bool,
        explicit_stdin: Option<bool>,
    },
    WorkspaceBackAndForth,
}

impl CmdArgs {
    pub const fn kind(&self) -> CmdKind {
        match self {
            Self::BalanceSizes { .. } => CmdKind::BalanceSizes,
            Self::Close { .. } => CmdKind::Close,
            Self::CloseAllWindowsButCurrent { .. } => CmdKind::CloseAllWindowsButCurrent,
            Self::Config { .. } => CmdKind::Config,
            Self::DebugWindows { .. } => CmdKind::DebugWindows,
            Self::Echo { .. } => CmdKind::Echo,
            Self::Enable { .. } => CmdKind::Enable,
            Self::Eval { .. } => CmdKind::Eval,
            Self::ExecAndForget { .. } => CmdKind::ExecAndForget,
            Self::False => CmdKind::False,
            Self::FlattenWorkspaceTree { .. } => CmdKind::FlattenWorkspaceTree,
            Self::Focus { .. } => CmdKind::Focus,
            Self::FocusBackAndForth => CmdKind::FocusBackAndForth,
            Self::FocusMonitor { .. } => CmdKind::FocusMonitor,
            Self::Fullscreen { .. } => CmdKind::Fullscreen,
            Self::Gaps { .. } => CmdKind::Gaps,
            Self::InstallBridge { .. } => CmdKind::InstallBridge,
            Self::JoinWith { .. } => CmdKind::JoinWith,
            Self::Layout { .. } => CmdKind::Layout,
            Self::ListApps { .. } => CmdKind::ListApps,
            Self::ListExecEnvVars => CmdKind::ListExecEnvVars,
            Self::ListModes { .. } => CmdKind::ListModes,
            Self::ListMonitors { .. } => CmdKind::ListMonitors,
            Self::ListWindows { .. } => CmdKind::ListWindows,
            Self::ListWorkspaces { .. } => CmdKind::ListWorkspaces,
            Self::MacosNativeFullscreen { .. } => CmdKind::MacosNativeFullscreen,
            Self::MacosNativeMinimize { .. } => CmdKind::MacosNativeMinimize,
            Self::Mode { .. } => CmdKind::Mode,
            Self::Move { .. } => CmdKind::Move,
            Self::MoveMouse { .. } => CmdKind::MoveMouse,
            Self::MoveNodeToMonitor { .. } => CmdKind::MoveNodeToMonitor,
            Self::MoveNodeToWorkspace { .. } => CmdKind::MoveNodeToWorkspace,
            Self::MoveWorkspaceToMonitor { .. } => CmdKind::MoveWorkspaceToMonitor,
            Self::RecoverWindows => CmdKind::RecoverWindows,
            Self::ReloadConfig { .. } => CmdKind::ReloadConfig,
            Self::Resize { .. } => CmdKind::Resize,
            Self::RunCallback { .. } => CmdKind::RunCallback,
            Self::Split { .. } => CmdKind::Split,
            Self::Subscribe { .. } => CmdKind::Subscribe,
            Self::SummonWorkspace { .. } => CmdKind::SummonWorkspace,
            Self::Swap { .. } => CmdKind::Swap,
            Self::Test { .. } => CmdKind::Test,
            Self::TestNot { .. } => CmdKind::TestNot,
            Self::TriggerBinding { .. } => CmdKind::TriggerBinding,
            Self::True => CmdKind::True,
            Self::Volume { .. } => CmdKind::Volume,
            Self::Workspace { .. } => CmdKind::Workspace,
            Self::WorkspaceBackAndForth => CmdKind::WorkspaceBackAndForth,
        }
    }

    /// Returns whether the CLI should read stdin for this command (`TDD.md §5.1`).
    ///
    /// Matches upstream `WorkspaceCmdArgs` / `MoveNodeToWorkspaceCmdArgs` / `EvalCmdArgs`:
    /// - Relative `workspace`/`move-node-to-workspace` (`next`/`prev`) require explicit `--stdin`
    ///   or `--no-stdin` when stdin is piped.
    /// - `eval --stdin <expr>` forwards stdin into the evaluated shell expression.
    pub fn expects_stdin(&self, stdin_is_piped: bool) -> Result<bool, String> {
        match self {
            Self::Workspace {
                target,
                explicit_stdin,
                ..
            }
            | Self::MoveNodeToWorkspace {
                target,
                explicit_stdin,
                ..
            } if target.is_relative() => match (stdin_is_piped, explicit_stdin) {
                (true, None) => Err(
                    "When stdin is piped into relative workspace/move-node-to-workspace, explicitly pass --stdin or --no-stdin"
                        .to_owned(),
                ),
                (_, Some(true)) => Ok(true),
                _ => Ok(false),
            },
            Self::Eval {
                use_stdin: true, ..
            } => Ok(true),
            _ => Ok(false),
        }
    }
}

/// Default `--format` templates matching upstream `List*CmdArgs.swift`.
pub fn default_format_for(kind: AeroObjKind) -> Vec<InterToken<InterVar>> {
    match kind {
        AeroObjKind::Window => vec![
            InterToken::InterVar(InterVar::Format(FormatVar::Window(
                WindowFormatVar::WindowId,
            ))),
            InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)),
            InterToken::Literal(" | ".to_owned()),
            InterToken::InterVar(InterVar::Format(FormatVar::App(AppFormatVar::AppName))),
            InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)),
            InterToken::Literal(" | ".to_owned()),
            InterToken::InterVar(InterVar::Format(FormatVar::Window(
                WindowFormatVar::WindowTitle,
            ))),
        ],
        AeroObjKind::Workspace => vec![InterToken::InterVar(InterVar::Format(
            FormatVar::Workspace(WorkspaceFormatVar::Workspace),
        ))],
        AeroObjKind::App => vec![
            InterToken::InterVar(InterVar::Format(FormatVar::App(AppFormatVar::AppPid))),
            InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)),
            InterToken::Literal(" | ".to_owned()),
            InterToken::InterVar(InterVar::Format(FormatVar::App(AppFormatVar::AppBundleId))),
            InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)),
            InterToken::Literal(" | ".to_owned()),
            InterToken::InterVar(InterVar::Format(FormatVar::App(AppFormatVar::AppName))),
        ],
        AeroObjKind::Monitor => vec![
            InterToken::InterVar(InterVar::Format(FormatVar::Monitor(
                MonitorFormatVar::MonitorId,
            ))),
            InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)),
            InterToken::Literal(" | ".to_owned()),
            InterToken::InterVar(InterVar::Format(FormatVar::Monitor(
                MonitorFormatVar::MonitorName,
            ))),
        ],
    }
}

/// Joins CLI arguments matching upstream `joinArgs.swift` (`ConfigCommand.swift`).
#[must_use]
pub fn join_shell_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            let has_ws = arg.chars().any(char::is_whitespace);
            let has_single_quote = arg.contains('\'');
            let has_double_quote = arg.contains('"');
            if has_double_quote && !has_single_quote {
                format!("'{arg}'")
            } else if has_single_quote && !has_double_quote {
                format!("\"{arg}\"")
            } else if has_single_quote && has_double_quote {
                let escaped = arg.replace('\'', "\\'").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else if has_ws {
                format!("'{arg}'")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_canonical_argv(mut argv: Vec<String>, canonical_cmd: Option<CmdKind>) -> String {
    if let (Some(first), Some(kind)) = (argv.first_mut(), canonical_cmd) {
        kind.as_str().clone_into(first);
    }
    join_shell_args(&argv)
}

fn unzip_shell<A, B>(shell: Shell<(A, B)>) -> (Shell<A>, Shell<B>) {
    match shell {
        Shell::Empty => (Shell::Empty, Shell::Empty),
        Shell::Cmd((a, b)) => (Shell::Cmd(a), Shell::Cmd(b)),
        Shell::Pipe(items) => {
            let (a, b) = items.into_iter().map(unzip_shell).unzip();
            (Shell::Pipe(a), Shell::Pipe(b))
        }
        Shell::And(items) => {
            let (a, b) = items.into_iter().map(unzip_shell).unzip();
            (Shell::And(a), Shell::And(b))
        }
        Shell::Or(items) => {
            let (a, b) = items.into_iter().map(unzip_shell).unzip();
            (Shell::Or(a), Shell::Or(b))
        }
        Shell::Seq(items) => {
            let (a, b) = items.into_iter().map(unzip_shell).unzip();
            (Shell::Seq(a), Shell::Seq(b))
        }
    }
}

/// Renders a raw shell command string into upstream `Shell<Command>.shellOfCommandsDescription`
/// canonical format (`Shell.swift:43-57`, `parseCmdArgs.swift:53-60`), canonicalizing command
/// aliases (`move-through` -> `move`, etc.).
#[must_use]
pub fn describe_shell_command_str(raw: &str, allow_exec_and_forget: bool) -> String {
    if allow_exec_and_forget {
        if let Some(rest) = raw.strip_prefix("exec-and-forget") {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                return format!("exec-and-forget{rest}");
            }
        }
    }
    match lex_and_parse_shell(raw) {
        Ok(ast) => ast.build_description(&|argv| {
            let canonical = argv
                .first()
                .and_then(|name| CmdKind::parse_cli_subcommand(name));
            format_canonical_argv(argv.clone(), canonical)
        }),
        Err(_) => raw.trim().to_owned(),
    }
}

/// Single-pass parser returning BOTH the typed `Shell<CmdArgs>` AST and its parallel
/// `Shell<String>` canonical description AST (`parseCommand.swift`, `parseCmdArgs.swift:53-60`).
///
/// Canonicalizes command aliases in descriptions (e.g. `move-through` -> `move`) and preserves
/// `Shell::Empty` structure for compound TOML array descriptions (`['', 'focus left']`).
pub fn parse_shell_commands_with_description(
    raw: &str,
    allow_exec_and_forget: bool,
    allow_eval: bool,
) -> ParsedCmd<(Shell<CmdArgs>, Shell<String>)> {
    if allow_exec_and_forget {
        if let Some(rest) = raw.strip_prefix("exec-and-forget") {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                let desc = format!("exec-and-forget{rest}");
                return ParsedCmd::Cmd((
                    Shell::Cmd(CmdArgs::ExecAndForget {
                        command_line: rest.to_owned(),
                    }),
                    Shell::Cmd(desc),
                ));
            }
        }
    }
    let shell_words = match lex_and_parse_shell(raw) {
        Ok(ast) => ast,
        Err(err) => return ParsedCmd::fail(err),
    };
    let mut help_out: Option<String> = None;
    let mapped = shell_words.try_map(&mut |argv| match parse_cmd_args(&argv) {
        ParsedCmd::Cmd(CmdArgs::Eval { .. }) if !allow_eval => {
            Err("Illegal eval (Tip: nested evals are forbidden)".to_owned())
        }
        ParsedCmd::Cmd(CmdArgs::Subscribe { .. }) => {
            Err("subscribe is not supported in the eval".to_owned())
        }
        ParsedCmd::Cmd(CmdArgs::RecoverWindows) => Err(
            "recover-windows is a host CLI command and cannot run inside eval/config".to_owned(),
        ),
        ParsedCmd::Cmd(CmdArgs::InstallBridge { .. }) => {
            Err("install-bridge is a host CLI command and cannot run inside eval/config".to_owned())
        }
        ParsedCmd::Cmd(cmd) => {
            let desc = format_canonical_argv(argv, Some(cmd.kind()));
            Ok((cmd, desc))
        }
        ParsedCmd::Help(help) => {
            help_out = Some(help);
            Err(String::new())
        }
        ParsedCmd::Failure { msg, .. } => Err(msg),
    });
    match mapped {
        Ok(paired) => ParsedCmd::Cmd(unzip_shell(paired)),
        Err(err) => {
            if let Some(help) = help_out {
                ParsedCmd::Help(help)
            } else {
                ParsedCmd::fail(err)
            }
        }
    }
}

/// Parses a single config/eval shell string into `Shell<CmdArgs>` (`parseCommand.swift`, TDD.md §4.2, §5.1).
///
/// When `allow_exec_and_forget` is `true` and `raw` starts with `"exec-and-forget"`, bypasses the
/// embedded shell lexer verbatim (matching upstream `parseCommand.swift:8-10`).
pub fn parse_shell_commands(
    raw: &str,
    allow_exec_and_forget: bool,
    allow_eval: bool,
) -> ParsedCmd<Shell<CmdArgs>> {
    match parse_shell_commands_with_description(raw, allow_exec_and_forget, allow_eval) {
        ParsedCmd::Cmd((ast, _)) => ParsedCmd::Cmd(ast),
        ParsedCmd::Help(help) => ParsedCmd::Help(help),
        ParsedCmd::Failure { msg, exit_code } => ParsedCmd::Failure { msg, exit_code },
    }
}
