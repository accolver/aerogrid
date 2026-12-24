//! Per-subcommand argument parsers for all 45 upstream + 2 operational commands.

use std::collections::BTreeSet;

use crate::LogicalWorkspaceName;
use crate::cmd::{
    BridgeTarget, CallbackKind, CardinalOrDfsArg, CmdArgs, CmdKind, ConfigQueryMode, DfsNextPrev,
    DirectionArg, FocusBoundariesActionArg, FocusBoundariesArg, FocusTargetArg, GapsTargetArg,
    InfixOperator,
    LayoutDescription, ListFormatSpec, MonitorDescription, MonitorIdFilter, MonitorTargetArg,
    MouseTarget, MoveBoundariesActionArg, NextPrev, ParsedCmd, ResizeDimensionArg, ResizeUnitsArg,
    ServerEventType, SplitArg, ToggleArg, VolumeAction, WorkspaceFilter, WorkspaceTarget,
    default_format_for,
};
use crate::format::{
    AeroObjKind, InterToken, InterVar, parse_format_tokens, parse_single_format_var,
    raw_interpolation_tokens, validate_format_for_json,
};

/// Parses a full CLI argument slice (starting with subcommand name at index `0`) into [`CmdArgs`].
pub fn parse_cmd_args(argv: &[String]) -> ParsedCmd<CmdArgs> {
    let Some(subcmd) = argv.first() else {
        return ParsedCmd::fail("Can't parse empty arguments");
    };
    let Some(kind) = CmdKind::parse_cli_subcommand(subcmd) else {
        return ParsedCmd::fail(format!("Unrecognized subcommand '{subcmd}'"));
    };
    let rest = &argv[1..];
    // Upstream compatibility: `--app-id` is an alias for `--app-bundle-id` on `list-windows`.
    let normalized: Vec<String>;
    let sub_args: &[String] = if kind == CmdKind::ListWindows {
        normalized = rest
            .iter()
            .map(|a| {
                if a == "--app-id" {
                    "--app-bundle-id".to_owned()
                } else {
                    a.clone()
                }
            })
            .collect();
        &normalized
    } else {
        rest
    };

    match kind {
        CmdKind::Focus
        | CmdKind::FocusBackAndForth
        | CmdKind::Move
        | CmdKind::JoinWith
        | CmdKind::Split
        | CmdKind::Swap
        | CmdKind::Layout
        | CmdKind::Resize
        | CmdKind::Gaps
        | CmdKind::BalanceSizes
        | CmdKind::FlattenWorkspaceTree => parse_tree_cmd(kind, sub_args),
        CmdKind::Workspace
        | CmdKind::WorkspaceBackAndForth
        | CmdKind::SummonWorkspace
        | CmdKind::MoveNodeToWorkspace
        | CmdKind::FocusMonitor
        | CmdKind::MoveNodeToMonitor
        | CmdKind::MoveWorkspaceToMonitor => parse_workspace_monitor_cmd(kind, sub_args),
        CmdKind::Fullscreen
        | CmdKind::Close
        | CmdKind::CloseAllWindowsButCurrent
        | CmdKind::MoveMouse
        | CmdKind::MacosNativeFullscreen
        | CmdKind::MacosNativeMinimize
        | CmdKind::Volume => parse_window_input_cmd(kind, sub_args),
        CmdKind::ListWindows
        | CmdKind::ListWorkspaces
        | CmdKind::ListMonitors
        | CmdKind::ListApps
        | CmdKind::ListModes
        | CmdKind::ListExecEnvVars
        | CmdKind::Config
        | CmdKind::DebugWindows => parse_inspection_cmd(kind, sub_args),
        CmdKind::Mode
        | CmdKind::Enable
        | CmdKind::ReloadConfig
        | CmdKind::Subscribe
        | CmdKind::Eval
        | CmdKind::Test
        | CmdKind::TestNot
        | CmdKind::True
        | CmdKind::False
        | CmdKind::Echo
        | CmdKind::RunCallback
        | CmdKind::TriggerBinding
        | CmdKind::ExecAndForget
        | CmdKind::RecoverWindows
        | CmdKind::InstallBridge => parse_control_and_ops_cmd(kind, sub_args),
    }
}

/// Parses a monitor description string (`main`, `secondary`, 1-based positive int, or regex pattern).
pub fn parse_monitor_description(raw: &str) -> Result<MonitorDescription, String> {
    if raw.is_empty() {
        return Err("Empty string is an illegal monitor description".to_owned());
    }
    match raw {
        "main" => Ok(MonitorDescription::Main),
        "secondary" => Ok(MonitorDescription::Secondary),
        _ => {
            if let Ok(num) = raw.parse::<i64>() {
                if num <= 0 {
                    return Err(format!("Monitor sequence number must be >= 1, got '{raw}'"));
                }
                let seq = u32::try_from(num)
                    .map_err(|_| format!("Monitor sequence number '{raw}' out of range"))?;
                Ok(MonitorDescription::SequenceNumber(seq))
            } else {
                Ok(MonitorDescription::Pattern(raw.to_owned()))
            }
        }
    }
}

struct Cursor<'a> {
    kind: CmdKind,
    args: &'a [String],
    idx: usize,
    positional_only: bool,
    seen_flags: BTreeSet<String>,
}

enum NextItem<'a> {
    Help,
    Flag(&'a str),
    Pos(&'a str),
    End,
}

impl<'a> Cursor<'a> {
    fn new(kind: CmdKind, args: &'a [String]) -> Self {
        Self {
            kind,
            args,
            idx: 0,
            positional_only: false,
            seen_flags: BTreeSet::new(),
        }
    }

    fn next_item(&mut self, allow_negative_number_pos: bool) -> Result<NextItem<'a>, String> {
        let Some(arg) = self.args.get(self.idx) else {
            return Ok(NextItem::End);
        };
        if !self.positional_only {
            if arg == "-h" || arg == "--help" {
                return Ok(NextItem::Help);
            }
            if is_dash_flag(arg) && !(allow_negative_number_pos && is_negative_number(arg)) {
                self.idx += 1;
                if !self.seen_flags.insert(arg.clone()) {
                    return Err(format!("Duplicated flag '{arg}'"));
                }
                return Ok(NextItem::Flag(arg.as_str()));
            }
        }
        self.idx += 1;
        Ok(NextItem::Pos(arg.as_str()))
    }

    fn next_flag_value(&mut self, flag: &str, placeholder: &str) -> Result<&'a str, String> {
        let Some(val) = self.args.get(self.idx) else {
            return Err(format!("{flag}: {placeholder} is mandatory"));
        };
        if is_dash_flag(val) {
            return Err(format!("{flag}: {placeholder} is mandatory"));
        }
        self.idx += 1;
        Ok(val.as_str())
    }

    fn next_raw_arg(&mut self) -> Option<&'a str> {
        let val = self.args.get(self.idx)?;
        self.idx += 1;
        Some(val.as_str())
    }

    /// Upstream `boolFlag` semantics (`SubArgParser.swift:18-20`): `--flag` is `true`,
    /// `--flag no` consumes `no` and yields `false`.
    fn consume_optional_no(&mut self) -> bool {
        if self.args.get(self.idx).is_some_and(|arg| arg == "no") {
            self.idx += 1;
            false
        } else {
            true
        }
    }

    fn consume_non_flag_values(&mut self) -> Vec<&'a str> {
        let mut out = Vec::new();
        while let Some(arg) = self.args.get(self.idx) {
            if !self.positional_only && is_dash_flag(arg) {
                break;
            }
            out.push(arg.as_str());
            self.idx += 1;
        }
        out
    }

    fn rest_slice(&mut self) -> &'a [String] {
        let slice = &self.args[self.idx..];
        self.idx = self.args.len();
        slice
    }

    fn help(&self) -> ParsedCmd<CmdArgs> {
        ParsedCmd::Help(self.kind.help_text().to_owned())
    }
}

fn is_dash_flag(arg: &str) -> bool {
    arg.starts_with('-') && arg != "-" && arg != "--"
}

fn is_negative_number(arg: &str) -> bool {
    let mut chars = arg.chars();
    chars.next() == Some('-') && chars.next().is_some_and(|c| c.is_ascii_digit())
}

fn parse_strict_u32(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u32>().ok()
}

fn parse_u64_id(raw: &str, label: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("Can't convert '{raw}' to {label}"))
}

fn parse_direction(raw: &str) -> Result<DirectionArg, String> {
    match raw {
        "left" => Ok(DirectionArg::Left),
        "down" => Ok(DirectionArg::Down),
        "up" => Ok(DirectionArg::Up),
        "right" => Ok(DirectionArg::Right),
        _ => Err(format!(
            "Can't parse '{raw}'. Possible values: (left|down|up|right)"
        )),
    }
}

fn parse_cardinal_or_dfs(raw: &str) -> Result<CardinalOrDfsArg, String> {
    match raw {
        "left" => Ok(CardinalOrDfsArg::Direction(DirectionArg::Left)),
        "down" => Ok(CardinalOrDfsArg::Direction(DirectionArg::Down)),
        "up" => Ok(CardinalOrDfsArg::Direction(DirectionArg::Up)),
        "right" => Ok(CardinalOrDfsArg::Direction(DirectionArg::Right)),
        "dfs-next" => Ok(CardinalOrDfsArg::Dfs(DfsNextPrev::DfsNext)),
        "dfs-prev" => Ok(CardinalOrDfsArg::Dfs(DfsNextPrev::DfsPrev)),
        _ => Err(format!(
            "Can't parse '{raw}'. Possible values: (left|down|up|right|dfs-next|dfs-prev)"
        )),
    }
}

fn parse_toggle_on_off(raw: &str) -> Result<ToggleArg, String> {
    match raw {
        "on" => Ok(ToggleArg::On),
        "off" => Ok(ToggleArg::Off),
        _ => Err(format!("Can't parse '{raw}'. Possible values: on|off")),
    }
}

fn parse_monitor_id_filters(values: &[&str]) -> Result<Vec<MonitorIdFilter>, String> {
    if values.is_empty() {
        return Err("<monitor>... is mandatory".to_owned());
    }
    let mut out = Vec::with_capacity(values.len());
    for &raw in values {
        match raw {
            "all" => out.push(MonitorIdFilter::All),
            "focused" => out.push(MonitorIdFilter::Focused),
            "mouse" => out.push(MonitorIdFilter::Mouse),
            _ => {
                let id = raw
                    .parse::<u32>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| {
                        format!(
                            "Can't parse monitor '{raw}'. Possible values: (all|focused|mouse|<monitor-id>)"
                        )
                    })?;
                out.push(MonitorIdFilter::Index(id));
            }
        }
    }
    Ok(out)
}

fn parse_monitor_target_from_pos(
    first: &str,
    saw_double_dash: bool,
    cur: &mut Cursor<'_>,
) -> Result<MonitorTargetArg, String> {
    if !saw_double_dash {
        match first {
            "next" => return Ok(MonitorTargetArg::Relative(NextPrev::Next)),
            "prev" => return Ok(MonitorTargetArg::Relative(NextPrev::Prev)),
            "left" => return Ok(MonitorTargetArg::Direction(DirectionArg::Left)),
            "down" => return Ok(MonitorTargetArg::Direction(DirectionArg::Down)),
            "up" => return Ok(MonitorTargetArg::Direction(DirectionArg::Up)),
            "right" => return Ok(MonitorTargetArg::Direction(DirectionArg::Right)),
            _ => {}
        }
    }
    let mut patterns = vec![parse_monitor_description(first)?];
    for extra in cur.consume_non_flag_values() {
        patterns.push(parse_monitor_description(extra)?);
    }
    Ok(MonitorTargetArg::Patterns(patterns))
}

fn parse_workspace_target_pos(arg: &str, saw_double_dash: bool) -> Result<WorkspaceTarget, String> {
    if !saw_double_dash {
        match arg {
            "next" => return Ok(WorkspaceTarget::Relative(NextPrev::Next)),
            "prev" => return Ok(WorkspaceTarget::Relative(NextPrev::Prev)),
            _ => {}
        }
    }
    LogicalWorkspaceName::parse(arg)
        .map(WorkspaceTarget::Direct)
        .map_err(|e| e.to_string())
}

fn parse_no_arg_cmd(kind: CmdKind, args: &[String], cmd: CmdArgs) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(kind, args);
    match cur.next_item(false) {
        Ok(NextItem::Help) => cur.help(),
        Ok(NextItem::End) => ParsedCmd::Cmd(cmd),
        Ok(NextItem::Flag(f)) => ParsedCmd::fail(format!("Unknown flag '{f}'")),
        Ok(NextItem::Pos(p)) => ParsedCmd::fail(format!("Unknown argument '{p}'")),
        Err(e) => ParsedCmd::fail(e),
    }
}

fn parse_optional_workspace_flag_cmd(
    kind: CmdKind,
    args: &[String],
    build: fn(Option<LogicalWorkspaceName>) -> CmdArgs,
) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(kind, args);
    let mut ws: Option<LogicalWorkspaceName> = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => return ParsedCmd::Cmd(build(ws)),
            Ok(NextItem::Flag("--workspace")) => {
                let raw = match cur.next_flag_value("--workspace", "<workspace>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match LogicalWorkspaceName::parse(raw) {
                    Ok(parsed) => ws = Some(parsed),
                    Err(e) => return ParsedCmd::fail(e.to_string()),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
}

// --- Group 1: Tree & Layout Commands ---

fn parse_tree_cmd(kind: CmdKind, args: &[String]) -> ParsedCmd<CmdArgs> {
    match kind {
        CmdKind::BalanceSizes => parse_optional_workspace_flag_cmd(kind, args, |workspace| {
            CmdArgs::BalanceSizes { workspace }
        }),
        CmdKind::FlattenWorkspaceTree => {
            parse_optional_workspace_flag_cmd(kind, args, |workspace| {
                CmdArgs::FlattenWorkspaceTree { workspace }
            })
        }
        CmdKind::FocusBackAndForth => parse_no_arg_cmd(kind, args, CmdArgs::FocusBackAndForth),
        CmdKind::Focus => parse_focus(args),
        CmdKind::Move => parse_move(args),
        CmdKind::JoinWith => parse_join_with(args),
        CmdKind::Split => parse_split(args),
        CmdKind::Swap => parse_swap(args),
        CmdKind::Layout => parse_layout(args),
        CmdKind::Resize => parse_resize(args),
        CmdKind::Gaps => parse_gaps(args),
        _ => ParsedCmd::fail("internal parser dispatch mismatch"),
    }
}

fn parse_focus(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Focus, args);
    let mut opts = FocusRawOpts::default();

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--ignore-floating")) => opts.ignore_floating = true,
            Ok(NextItem::Flag("--wrap-around")) => opts.wrap_around = true,
            Ok(NextItem::Flag("--fail-if-fullscreen")) => opts.fail_fs = true,
            Ok(NextItem::Flag("--fail-if-macos-native-fullscreen")) => opts.fail_native_fs = true,
            Ok(NextItem::Flag("--window-id")) => match cur
                .next_flag_value("--window-id", "<window-id>")
                .and_then(|v| parse_u64_id(v, "window ID"))
            {
                Ok(id) => opts.window_id = Some(id),
                Err(e) => return ParsedCmd::fail(e),
            },
            Ok(NextItem::Flag("--dfs-index")) => match cur
                .next_flag_value("--dfs-index", "<dfs-index>")
                .and_then(|v| {
                    v.parse::<u32>()
                        .map_err(|_| format!("Can't convert '{v}' to UInt32"))
                }) {
                Ok(idx) => opts.dfs_index = Some(idx),
                Err(e) => return ParsedCmd::fail(e),
            },
            Ok(NextItem::Flag("--boundaries")) => match cur
                .next_flag_value("--boundaries", "<boundary>")
                .and_then(parse_focus_boundary)
            {
                Ok(b) => opts.raw_boundaries = Some(b),
                Err(e) => return ParsedCmd::fail(e),
            },
            Ok(NextItem::Flag("--boundaries-action")) => match cur
                .next_flag_value("--boundaries-action", "<action>")
                .and_then(parse_focus_boundaries_action)
            {
                Ok(a) => opts.raw_action = Some(a),
                Err(e) => return ParsedCmd::fail(e),
            },
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if opts.dir_or_dfs.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match parse_cardinal_or_dfs(p) {
                    Ok(t) => opts.dir_or_dfs = Some(t),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    finalize_focus(opts)
}

#[derive(Default, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
struct FocusRawOpts {
    ignore_floating: bool,
    window_id: Option<u64>,
    dfs_index: Option<u32>,
    raw_boundaries: Option<FocusBoundariesArg>,
    raw_action: Option<FocusBoundariesActionArg>,
    wrap_around: bool,
    fail_fs: bool,
    fail_native_fs: bool,
    dir_or_dfs: Option<CardinalOrDfsArg>,
}

fn parse_focus_boundary(v: &str) -> Result<FocusBoundariesArg, String> {
    match v {
        "workspace" => Ok(FocusBoundariesArg::Workspace),
        "all-monitors-outer-frame" => Ok(FocusBoundariesArg::AllMonitorsOuterFrame),
        _ => Err(format!("Can't parse boundary '{v}'")),
    }
}

fn parse_focus_boundaries_action(v: &str) -> Result<FocusBoundariesActionArg, String> {
    match v {
        "stop" => Ok(FocusBoundariesActionArg::Stop),
        "fail" => Ok(FocusBoundariesActionArg::Fail),
        "wrap-around-the-workspace" => Ok(FocusBoundariesActionArg::WrapAroundTheWorkspace),
        "wrap-around-all-monitors" => Ok(FocusBoundariesActionArg::WrapAroundAllMonitors),
        _ => Err(format!("Can't parse boundaries action '{v}'")),
    }
}

fn finalize_focus(opts: FocusRawOpts) -> ParsedCmd<CmdArgs> {
    if opts.wrap_around && (opts.raw_boundaries.is_some() || opts.raw_action.is_some()) {
        return ParsedCmd::fail(
            "Conflicting flags: --wrap-around with --boundaries/--boundaries-action",
        );
    }
    let has_other_opts = opts.ignore_floating
        || opts.wrap_around
        || opts.raw_boundaries.is_some()
        || opts.raw_action.is_some()
        || opts.fail_fs
        || opts.fail_native_fs;
    if opts.window_id.is_some() && has_other_opts {
        return ParsedCmd::fail("--window-id is incompatible with other options");
    }
    if opts.dfs_index.is_some() && has_other_opts {
        return ParsedCmd::fail("--dfs-index is incompatible with other options");
    }
    let targets = usize::from(opts.window_id.is_some())
        + usize::from(opts.dfs_index.is_some())
        + usize::from(opts.dir_or_dfs.is_some());
    if targets != 1 {
        return ParsedCmd::fail(
            "Exactly one target must be specified (<direction>|dfs-next|dfs-prev|--window-id|--dfs-index)",
        );
    }
    let target = if let Some(id) = opts.window_id {
        FocusTargetArg::WindowId(id)
    } else if let Some(idx) = opts.dfs_index {
        FocusTargetArg::DfsIndex(idx)
    } else if let Some(CardinalOrDfsArg::Direction(d)) = opts.dir_or_dfs {
        FocusTargetArg::Direction(d)
    } else if let Some(CardinalOrDfsArg::Dfs(d)) = opts.dir_or_dfs {
        FocusTargetArg::DfsRelative(d)
    } else {
        return ParsedCmd::fail("Missing focus target");
    };

    let boundaries = opts.raw_boundaries.unwrap_or(FocusBoundariesArg::Workspace);
    let boundaries_action = if opts.wrap_around {
        FocusBoundariesActionArg::WrapAroundTheWorkspace
    } else {
        opts.raw_action.unwrap_or(FocusBoundariesActionArg::Stop)
    };
    if boundaries == FocusBoundariesArg::Workspace
        && boundaries_action == FocusBoundariesActionArg::WrapAroundAllMonitors
    {
        return ParsedCmd::fail(
            "wrap-around-all-monitors requires --boundaries all-monitors-outer-frame",
        );
    }
    if matches!(target, FocusTargetArg::DfsRelative(_))
        && boundaries == FocusBoundariesArg::AllMonitorsOuterFrame
    {
        return ParsedCmd::fail(
            "--boundaries all-monitors-outer-frame is incompatible with dfs-next/dfs-prev",
        );
    }
    if matches!(target, FocusTargetArg::DfsRelative(_)) && (opts.fail_fs || opts.fail_native_fs) {
        return ParsedCmd::fail(
            "--fail-if-fullscreen/--fail-if-macos-native-fullscreen require using (left|down|up|right) argument",
        );
    }

    ParsedCmd::Cmd(CmdArgs::Focus {
        target,
        ignore_floating: opts.ignore_floating,
        boundaries,
        boundaries_action,
        fail_if_fullscreen: opts.fail_fs,
        fail_if_macos_native_fullscreen: opts.fail_native_fs,
    })
}

fn parse_move(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Move, args);
    let mut window_id = None;
    let mut boundaries = FocusBoundariesArg::Workspace;
    let mut action = MoveBoundariesActionArg::CreateImplicitContainer;
    let mut fail_fs = false;
    let mut fail_native_fs = false;
    let mut direction = None;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag("--boundaries")) => {
                let v = match cur.next_flag_value("--boundaries", "<boundary>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                boundaries = match v {
                    "workspace" => FocusBoundariesArg::Workspace,
                    "all-monitors-outer-frame" => FocusBoundariesArg::AllMonitorsOuterFrame,
                    _ => return ParsedCmd::fail(format!("Can't parse boundary '{v}'")),
                };
            }
            Ok(NextItem::Flag("--boundaries-action")) => {
                let v = match cur.next_flag_value("--boundaries-action", "<action>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                action = match v {
                    "stop" => MoveBoundariesActionArg::Stop,
                    "fail" => MoveBoundariesActionArg::Fail,
                    "create-implicit-container" => MoveBoundariesActionArg::CreateImplicitContainer,
                    _ => return ParsedCmd::fail(format!("Can't parse boundaries action '{v}'")),
                };
            }
            Ok(NextItem::Flag("--fail-if-fullscreen")) => fail_fs = true,
            Ok(NextItem::Flag("--fail-if-macos-native-fullscreen")) => fail_native_fs = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if direction.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match parse_direction(p) {
                    Ok(d) => direction = Some(d),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    let Some(direction) = direction else {
        return ParsedCmd::fail("Argument '(left|down|up|right)' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::Move {
        direction,
        window_id,
        boundaries,
        boundaries_action: action,
        fail_if_fullscreen: fail_fs,
        fail_if_macos_native_fullscreen: fail_native_fs,
    })
}

fn parse_join_with(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::JoinWith, args);
    let mut window_id = None;
    let mut direction = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if direction.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match parse_direction(p) {
                    Ok(d) => direction = Some(d),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(direction) = direction else {
        return ParsedCmd::fail("Argument '(left|down|up|right)' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::JoinWith {
        direction,
        window_id,
    })
}

fn parse_split(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Split, args);
    let mut window_id = None;
    let mut split_arg = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if split_arg.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                split_arg = match p {
                    "horizontal" => Some(SplitArg::Horizontal),
                    "vertical" => Some(SplitArg::Vertical),
                    "opposite" => Some(SplitArg::Opposite),
                    _ => {
                        return ParsedCmd::fail(format!(
                            "Can't parse '{p}'. Possible values: (horizontal|vertical|opposite)"
                        ));
                    }
                };
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(arg) = split_arg else {
        return ParsedCmd::fail("Argument '(horizontal|vertical|opposite)' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::Split { arg, window_id })
}

fn parse_swap(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Swap, args);
    let mut swap_focus = false;
    let mut wrap_around = false;
    let mut window_id = None;
    let mut target = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--swap-focus")) => swap_focus = true,
            Ok(NextItem::Flag("--wrap-around")) => wrap_around = true,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match parse_cardinal_or_dfs(p) {
                    Ok(t) => target = Some(t),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(target) = target else {
        return ParsedCmd::fail("Argument '(left|down|up|right|dfs-next|dfs-prev)' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::Swap {
        target,
        swap_focus,
        wrap_around,
        window_id,
    })
}

fn parse_layout(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Layout, args);
    let mut window_id = None;
    let mut workspace = None;
    let mut root = false;
    let mut fail_if_noop = false;
    let mut for_next = false;
    let mut toggle_between = Vec::new();

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag("--workspace")) => {
                let v = match cur.next_flag_value("--workspace", "<workspace>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match LogicalWorkspaceName::parse(v) {
                    Ok(ws) => workspace = Some(ws),
                    Err(e) => return ParsedCmd::fail(e.to_string()),
                }
            }
            Ok(NextItem::Flag("--root")) => root = true,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag("--for-next-detected-window")) => for_next = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => match LayoutDescription::parse(p) {
                Some(desc) => toggle_between.push(desc),
                None => return ParsedCmd::fail(format!("Can't parse layout '{p}'")),
            },
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    if toggle_between.is_empty() {
        return ParsedCmd::fail("At least one <layout> argument is mandatory");
    }
    if window_id.is_some() && workspace.is_some() {
        return ParsedCmd::fail("Conflicting flags: --window-id, --workspace");
    }
    if workspace.is_some() && !root {
        return ParsedCmd::fail("--workspace flag requires using an explicit --root flag");
    }
    if fail_if_noop && toggle_between.len() > 1 {
        return ParsedCmd::fail("--fail-if-noop allows only one <target-layout> argument");
    }
    if for_next && (window_id.is_some() || workspace.is_some() || root || fail_if_noop) {
        return ParsedCmd::fail("--for-next-detected-window conflicts with all other flags");
    }
    if for_next
        && (toggle_between.len() != 1
            || !matches!(
                toggle_between[0],
                LayoutDescription::Tiling | LayoutDescription::Floating
            ))
    {
        return ParsedCmd::fail(
            "layout command: --for-next-detected-window allows only one tiling|floating <target-layout> argument",
        );
    }
    if root
        && toggle_between
            .iter()
            .any(|l| matches!(l, LayoutDescription::Tiling | LayoutDescription::Floating))
    {
        return ParsedCmd::fail("layout command: --root and tiling|floating are incompatible");
    }

    ParsedCmd::Cmd(CmdArgs::Layout {
        toggle_between,
        window_id,
        workspace,
        root,
        fail_if_noop,
        for_next_detected_window: for_next,
    })
}

fn parse_resize(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Resize, args);
    let mut window_id = None;
    let mut dim = None;
    let mut units = None;

    loop {
        match cur.next_item(true) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if dim.is_none() {
                    dim = match p {
                        "width" => Some(ResizeDimensionArg::Width),
                        "height" => Some(ResizeDimensionArg::Height),
                        "smart" => Some(ResizeDimensionArg::Smart),
                        "smart-opposite" => Some(ResizeDimensionArg::SmartOpposite),
                        _ => {
                            return ParsedCmd::fail(format!(
                                "Can't parse '{p}'. Possible values: (smart|smart-opposite|width|height)"
                            ));
                        }
                    };
                } else if units.is_none() {
                    let parsed = if let Some(rest) = p.strip_prefix('+') {
                        parse_strict_u32(rest).map(ResizeUnitsArg::Add)
                    } else if let Some(rest) = p.strip_prefix('-') {
                        parse_strict_u32(rest).map(ResizeUnitsArg::Subtract)
                    } else {
                        parse_strict_u32(p).map(ResizeUnitsArg::Set)
                    };
                    match parsed {
                        Some(u) => units = Some(u),
                        None => {
                            return ParsedCmd::fail("<number> argument must be a number");
                        }
                    }
                } else {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    let (Some(dimension), Some(units)) = (dim, units) else {
        return ParsedCmd::fail(
            "Arguments '(smart|smart-opposite|width|height)' and '[+|-]<number>' are mandatory",
        );
    };
    ParsedCmd::Cmd(CmdArgs::Resize {
        dimension,
        units,
        window_id,
    })
}

fn parse_gaps(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Gaps, args);
    let mut target = None;
    let mut units = None;

    loop {
        match cur.next_item(true) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if target.is_none() {
                    target = match p {
                        "all" => Some(GapsTargetArg::All),
                        "inner" => Some(GapsTargetArg::Inner),
                        "inner-horizontal" => Some(GapsTargetArg::InnerHorizontal),
                        "inner-vertical" => Some(GapsTargetArg::InnerVertical),
                        "outer" => Some(GapsTargetArg::Outer),
                        _ => {
                            return ParsedCmd::fail(format!(
                                "Can't parse '{p}'. Possible values: (all|inner|inner-horizontal|inner-vertical|outer)"
                            ));
                        }
                    };
                } else if units.is_none() {
                    let parsed = if let Some(rest) = p.strip_prefix('+') {
                        parse_strict_u32(rest).map(ResizeUnitsArg::Add)
                    } else if let Some(rest) = p.strip_prefix('-') {
                        parse_strict_u32(rest).map(ResizeUnitsArg::Subtract)
                    } else {
                        parse_strict_u32(p).map(ResizeUnitsArg::Set)
                    };
                    match parsed {
                        Some(u) => units = Some(u),
                        None => {
                            return ParsedCmd::fail("<number> argument must be a number");
                        }
                    }
                } else {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    let (Some(target), Some(units)) = (target, units) else {
        return ParsedCmd::fail(
            "Arguments '(all|inner|inner-horizontal|inner-vertical|outer)' and '[+|-]<number>' are mandatory",
        );
    };
    ParsedCmd::Cmd(CmdArgs::Gaps { target, units })
}

// --- Group 2: Workspace & Monitor Commands ---

fn parse_workspace_monitor_cmd(kind: CmdKind, args: &[String]) -> ParsedCmd<CmdArgs> {
    match kind {
        CmdKind::WorkspaceBackAndForth => {
            parse_no_arg_cmd(kind, args, CmdArgs::WorkspaceBackAndForth)
        }
        CmdKind::Workspace => parse_workspace(args),
        CmdKind::SummonWorkspace => parse_summon_workspace(args),
        CmdKind::MoveNodeToWorkspace => parse_move_node_to_workspace(args),
        CmdKind::FocusMonitor => parse_focus_monitor(args),
        CmdKind::MoveNodeToMonitor => parse_move_node_to_monitor(args),
        CmdKind::MoveWorkspaceToMonitor => parse_move_workspace_to_monitor(args),
        _ => ParsedCmd::fail("internal parser dispatch mismatch"),
    }
}

fn parse_workspace(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Workspace, args);
    let mut auto_baf = false;
    let mut wrap_around = false;
    let mut fail_if_noop = false;
    let mut explicit_stdin: Option<bool> = None;
    let mut target: Option<WorkspaceTarget> = None;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--auto-back-and-forth")) => auto_baf = true,
            Ok(NextItem::Flag("--wrap-around")) => wrap_around = true,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag("--stdin")) => {
                if explicit_stdin.is_some() {
                    return ParsedCmd::fail("Conflicting flags: --no-stdin, --stdin");
                }
                explicit_stdin = Some(true);
            }
            Ok(NextItem::Flag("--no-stdin")) => {
                if explicit_stdin.is_some() {
                    return ParsedCmd::fail("Conflicting flags: --no-stdin, --stdin");
                }
                explicit_stdin = Some(false);
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && target.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match parse_workspace_target_pos(p, cur.positional_only) {
                    Ok(t) => target = Some(t),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    let Some(target) = target else {
        return ParsedCmd::fail("Argument '(<workspace-name>|next|prev)' is mandatory");
    };
    if wrap_around && !target.is_relative() {
        return ParsedCmd::fail("--wrap-around requires using (next|prev) argument");
    }
    if auto_baf && target.is_relative() {
        return ParsedCmd::fail("--auto-back-and-forth is incompatible with (next|prev)");
    }
    if fail_if_noop && target.is_relative() {
        return ParsedCmd::fail("--fail-if-noop is incompatible with (next|prev)");
    }
    if auto_baf && fail_if_noop {
        return ParsedCmd::fail("--fail-if-noop is incompatible with --auto-back-and-forth");
    }
    if explicit_stdin.is_some() && !target.is_relative() {
        return ParsedCmd::fail("--stdin and --no-stdin require using (next|prev) argument");
    }

    ParsedCmd::Cmd(CmdArgs::Workspace {
        target,
        auto_back_and_forth: auto_baf,
        wrap_around,
        fail_if_noop,
        explicit_stdin,
    })
}

fn parse_summon_workspace(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::SummonWorkspace, args);
    let mut fail_if_noop = false;
    let mut target = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && target.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match LogicalWorkspaceName::parse(p) {
                    Ok(name) => target = Some(name),
                    Err(e) => return ParsedCmd::fail(e.to_string()),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(target) = target else {
        return ParsedCmd::fail("Argument '<workspace>' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::SummonWorkspace {
        target,
        fail_if_noop,
    })
}

fn parse_move_node_to_workspace(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::MoveNodeToWorkspace, args);
    let mut wrap_around = false;
    let mut fail_if_noop = false;
    let mut window_id = None;
    let mut focus_follows = false;
    let mut explicit_stdin: Option<bool> = None;
    let mut target: Option<WorkspaceTarget> = None;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--wrap-around")) => wrap_around = true,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag("--focus-follows-window")) => focus_follows = true,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag("--stdin")) => {
                if explicit_stdin.is_some() {
                    return ParsedCmd::fail("Conflicting flags: --no-stdin, --stdin");
                }
                explicit_stdin = Some(true);
            }
            Ok(NextItem::Flag("--no-stdin")) => {
                if explicit_stdin.is_some() {
                    return ParsedCmd::fail("Conflicting flags: --no-stdin, --stdin");
                }
                explicit_stdin = Some(false);
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && target.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match parse_workspace_target_pos(p, cur.positional_only) {
                    Ok(t) => target = Some(t),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    let Some(target) = target else {
        return ParsedCmd::fail("Argument '(<workspace-name>|next|prev)' is mandatory");
    };
    if wrap_around && !target.is_relative() {
        return ParsedCmd::fail("--wrap-around requires using (prev|next) argument");
    }
    if fail_if_noop && target.is_relative() {
        return ParsedCmd::fail("--fail-if-noop is incompatible with (next|prev)");
    }
    if window_id.is_some() && target.is_relative() {
        return ParsedCmd::fail("--window-id is incompatible with (next|prev)");
    }
    if explicit_stdin.is_some() && !target.is_relative() {
        return ParsedCmd::fail("--stdin and --no-stdin require using (next|prev) argument");
    }

    ParsedCmd::Cmd(CmdArgs::MoveNodeToWorkspace {
        target,
        wrap_around,
        fail_if_noop,
        window_id,
        focus_follows_window: focus_follows,
        explicit_stdin,
    })
}

fn parse_focus_monitor(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::FocusMonitor, args);
    let mut wrap_around = false;
    let mut target = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--wrap-around")) => wrap_around = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && target.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                let saw_dd = cur.positional_only;
                match parse_monitor_target_from_pos(p, saw_dd, &mut cur) {
                    Ok(t) => target = Some(t),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(target) = target else {
        return ParsedCmd::fail("Monitor target argument is mandatory");
    };
    if wrap_around && target.is_patterns() {
        return ParsedCmd::fail("--wrap-around is incompatible with <monitor-pattern> argument");
    }
    ParsedCmd::Cmd(CmdArgs::FocusMonitor {
        target,
        wrap_around,
    })
}

fn parse_move_node_to_monitor(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::MoveNodeToMonitor, args);
    let mut wrap_around = false;
    let mut window_id = None;
    let mut focus_follows = false;
    let mut fail_if_noop = false;
    let mut target = None;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--wrap-around")) => wrap_around = true,
            Ok(NextItem::Flag("--focus-follows-window")) => focus_follows = true,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && target.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                let saw_dd = cur.positional_only;
                match parse_monitor_target_from_pos(p, saw_dd, &mut cur) {
                    Ok(t) => target = Some(t),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    let Some(target) = target else {
        return ParsedCmd::fail("Monitor target argument is mandatory");
    };
    if wrap_around && target.is_patterns() {
        return ParsedCmd::fail("--wrap-around is incompatible with <monitor-pattern> argument");
    }
    if fail_if_noop && !target.is_patterns() {
        return ParsedCmd::fail("--fail-if-noop requires <monitor-pattern> argument");
    }
    ParsedCmd::Cmd(CmdArgs::MoveNodeToMonitor {
        target,
        wrap_around,
        window_id,
        focus_follows_window: focus_follows,
        fail_if_noop,
    })
}

fn parse_move_workspace_to_monitor(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::MoveWorkspaceToMonitor, args);
    let mut wrap_around = false;
    let mut workspace = None;
    let mut target = None;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--wrap-around")) => wrap_around = true,
            Ok(NextItem::Flag("--workspace")) => {
                let v = match cur.next_flag_value("--workspace", "<workspace>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match LogicalWorkspaceName::parse(v) {
                    Ok(ws) => workspace = Some(ws),
                    Err(e) => return ParsedCmd::fail(e.to_string()),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && target.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                let saw_dd = cur.positional_only;
                match parse_monitor_target_from_pos(p, saw_dd, &mut cur) {
                    Ok(t) => target = Some(t),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    let Some(target) = target else {
        return ParsedCmd::fail("Monitor target argument is mandatory");
    };
    if wrap_around && target.is_patterns() {
        return ParsedCmd::fail("--wrap-around is incompatible with <monitor-pattern> argument");
    }
    ParsedCmd::Cmd(CmdArgs::MoveWorkspaceToMonitor {
        target,
        wrap_around,
        workspace,
    })
}

// --- Group 3: Window & Input Commands ---

fn parse_window_input_cmd(kind: CmdKind, args: &[String]) -> ParsedCmd<CmdArgs> {
    match kind {
        CmdKind::Fullscreen => parse_fullscreen(args),
        CmdKind::Close => parse_close(args),
        CmdKind::CloseAllWindowsButCurrent => parse_close_all_but_current(args),
        CmdKind::MoveMouse => parse_move_mouse(args),
        CmdKind::MacosNativeFullscreen => parse_native_fullscreen(args),
        CmdKind::MacosNativeMinimize => parse_native_minimize(args),
        CmdKind::Volume => parse_volume(args),
        _ => ParsedCmd::fail("internal parser dispatch mismatch"),
    }
}

fn parse_fullscreen(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Fullscreen, args);
    let mut toggle = ToggleArg::Toggle;
    let mut saw_pos = false;
    let mut no_outer_gaps = false;
    let mut fail_if_noop = false;
    let mut window_id = None;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--no-outer-gaps")) => no_outer_gaps = true,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if saw_pos {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match parse_toggle_on_off(p) {
                    Ok(t) => {
                        toggle = t;
                        saw_pos = true;
                    }
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    if toggle == ToggleArg::Off && no_outer_gaps {
        return ParsedCmd::fail("--no-outer-gaps is incompatible with 'off' argument");
    }
    if fail_if_noop && toggle == ToggleArg::Toggle {
        return ParsedCmd::fail("--fail-if-noop requires 'on' or 'off' argument");
    }
    ParsedCmd::Cmd(CmdArgs::Fullscreen {
        toggle,
        no_outer_gaps,
        fail_if_noop,
        window_id,
    })
}

fn parse_close(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Close, args);
    let mut quit_if_last = false;
    let mut window_id = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--quit-if-last-window")) => quit_if_last = true,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    ParsedCmd::Cmd(CmdArgs::Close {
        quit_if_last_window: quit_if_last,
        window_id,
    })
}

fn parse_close_all_but_current(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::CloseAllWindowsButCurrent, args);
    let mut quit_if_last = false;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--quit-if-last-window")) => quit_if_last = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    ParsedCmd::Cmd(CmdArgs::CloseAllWindowsButCurrent {
        quit_if_last_window: quit_if_last,
    })
}

fn parse_move_mouse(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::MoveMouse, args);
    let mut fail_if_noop = false;
    let mut target = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                target = match p {
                    "monitor-lazy-center" => Some(MouseTarget::MonitorLazyCenter),
                    "monitor-force-center" => Some(MouseTarget::MonitorForceCenter),
                    "window-lazy-center" => Some(MouseTarget::WindowLazyCenter),
                    "window-force-center" => Some(MouseTarget::WindowForceCenter),
                    _ => return ParsedCmd::fail(format!("Unknown mouse position '{p}'")),
                };
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(target) = target else {
        return ParsedCmd::fail("Argument '<mouse-position>' is mandatory");
    };
    if fail_if_noop
        && !matches!(
            target,
            MouseTarget::MonitorLazyCenter | MouseTarget::WindowLazyCenter
        )
    {
        return ParsedCmd::fail(
            "--fail-if-noop is only compatible with window-lazy-center or monitor-lazy-center",
        );
    }
    ParsedCmd::Cmd(CmdArgs::MoveMouse {
        target,
        fail_if_noop,
    })
}

fn parse_native_fullscreen(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::MacosNativeFullscreen, args);
    let mut toggle = ToggleArg::Toggle;
    let mut saw_pos = false;
    let mut fail_if_noop = false;
    let mut window_id = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if saw_pos {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                match parse_toggle_on_off(p) {
                    Ok(t) => {
                        toggle = t;
                        saw_pos = true;
                    }
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    if fail_if_noop && toggle == ToggleArg::Toggle {
        return ParsedCmd::fail("--fail-if-noop requires 'on' or 'off' argument");
    }
    ParsedCmd::Cmd(CmdArgs::MacosNativeFullscreen {
        toggle,
        fail_if_noop,
        window_id,
    })
}

fn parse_native_minimize(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::MacosNativeMinimize, args);
    let mut window_id = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    ParsedCmd::Cmd(CmdArgs::MacosNativeMinimize { window_id })
}

fn parse_volume(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Volume, args);
    let mut gui = true;
    let mut action = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--no-gui")) => gui = false,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if action.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                action = match p {
                    "up" => Some(VolumeAction::Up),
                    "down" => Some(VolumeAction::Down),
                    "mute-toggle" => Some(VolumeAction::MuteToggle),
                    "mute-on" => Some(VolumeAction::MuteOn),
                    "mute-off" => Some(VolumeAction::MuteOff),
                    "set" => {
                        let Some(raw_num) = cur.next_raw_arg() else {
                            return ParsedCmd::fail("set argument must be followed by <number>");
                        };
                        let Ok(val) = raw_num.parse::<i64>() else {
                            return ParsedCmd::fail(format!("Can't parse number '{raw_num}'"));
                        };
                        let Ok(pct) = u8::try_from(val) else {
                            return ParsedCmd::fail(format!(
                                "{val} must be in range from 0 to 100"
                            ));
                        };
                        if pct > 100 {
                            return ParsedCmd::fail(format!(
                                "{pct} must be in range from 0 to 100"
                            ));
                        }
                        Some(VolumeAction::Set(pct))
                    }
                    _ => {
                        return ParsedCmd::fail(format!(
                            "Unknown argument '{p}'. Possible values: (up|down|mute-toggle|mute-on|mute-off|set)"
                        ));
                    }
                };
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(action) = action else {
        return ParsedCmd::fail(
            "Argument '(up|down|mute-toggle|mute-on|mute-off|set)' is mandatory",
        );
    };
    ParsedCmd::Cmd(CmdArgs::Volume { action, gui })
}

// --- Group 4: Inspection & Formatting Commands ---

fn parse_inspection_cmd(kind: CmdKind, args: &[String]) -> ParsedCmd<CmdArgs> {
    match kind {
        CmdKind::ListExecEnvVars => parse_no_arg_cmd(kind, args, CmdArgs::ListExecEnvVars),
        CmdKind::DebugWindows => parse_debug_windows(args),
        CmdKind::Config => parse_config_cmd(args),
        CmdKind::ListModes => parse_list_modes(args),
        CmdKind::ListApps => parse_list_apps(args),
        CmdKind::ListMonitors => parse_list_monitors(args),
        CmdKind::ListWorkspaces => parse_list_workspaces(args),
        CmdKind::ListWindows => parse_list_windows(args),
        _ => ParsedCmd::fail("internal parser dispatch mismatch"),
    }
}

fn parse_debug_windows(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::DebugWindows, args);
    let mut window_id = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => return ParsedCmd::Cmd(CmdArgs::DebugWindows { window_id }),
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
}

fn parse_config_cmd(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Config, args);
    let mut json = false;
    let mut keys = false;
    let mut major_keys = false;
    let mut all_keys = false;
    let mut config_path = false;
    let mut get_key: Option<String> = None;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--json")) => json = true,
            Ok(NextItem::Flag("--keys")) => keys = true,
            Ok(NextItem::Flag("--major-keys")) => major_keys = true,
            Ok(NextItem::Flag("--all-keys")) => all_keys = true,
            Ok(NextItem::Flag("--config-path")) => config_path = true,
            Ok(NextItem::Flag("--get")) => {
                let v = match cur.next_flag_value("--get", "<name>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                get_key = Some(v.to_owned());
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    let modes = usize::from(get_key.is_some())
        + usize::from(major_keys)
        + usize::from(all_keys)
        + usize::from(config_path);
    if modes == 0 {
        return ParsedCmd::fail(
            "Mandatory flag is not specified (--get|--major-keys|--all-keys|--config-path)",
        );
    }
    if modes > 1 {
        return ParsedCmd::fail(
            "Conflicting flags: only one of --get, --major-keys, --all-keys, --config-path is allowed",
        );
    }
    if keys && get_key.is_none() {
        return ParsedCmd::fail("--keys flag requires --get flag");
    }
    if json && get_key.is_none() {
        return ParsedCmd::fail("--json flag requires --get flag");
    }

    let mode = if let Some(key) = get_key {
        ConfigQueryMode::GetKey { key, json, keys }
    } else if major_keys {
        ConfigQueryMode::MajorKeys
    } else if all_keys {
        ConfigQueryMode::AllKeys
    } else {
        ConfigQueryMode::ConfigPath
    };
    ParsedCmd::Cmd(CmdArgs::Config { mode })
}

fn parse_list_modes(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::ListModes, args);
    let mut current = false;
    let mut count = false;
    let mut json = false;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--current")) => current = true,
            Ok(NextItem::Flag("--count")) => count = true,
            Ok(NextItem::Flag("--json")) => json = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    if count && (current || json) {
        return ParsedCmd::fail("--count conflicts with --current and --json");
    }
    ParsedCmd::Cmd(CmdArgs::ListModes {
        current,
        output_only_count: count,
        json,
    })
}

fn validate_list_formatting(
    custom_format: Option<Vec<InterToken<InterVar>>>,
    count: bool,
    json: bool,
    kind: AeroObjKind,
) -> Result<ListFormatSpec, String> {
    if count && (custom_format.is_some() || json) {
        return Err("--count conflicts with --format and --json".to_owned());
    }
    let effective_custom = custom_format.filter(|toks| !toks.is_empty());
    if let Some(fmt) = effective_custom {
        if json {
            validate_format_for_json(&fmt)?;
        }
        Ok(ListFormatSpec {
            tokens: fmt,
            is_default: false,
        })
    } else {
        Ok(ListFormatSpec {
            tokens: default_format_for(kind),
            is_default: true,
        })
    }
}

fn parse_list_apps(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::ListApps, args);
    let mut macos_hidden: Option<bool> = None;
    let mut custom_format = None;
    let mut count = false;
    let mut json = false;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--macos-native-hidden")) => {
                macos_hidden = Some(cur.consume_optional_no());
            }
            Ok(NextItem::Flag("--format")) => {
                let v = match cur.next_flag_value("--format", "<output-format>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_format_tokens(v) {
                    Ok(toks) => custom_format = Some(toks),
                    Err(e) => {
                        return ParsedCmd::fail(format!("Failed to parse <output-format>. {e}"));
                    }
                }
            }
            Ok(NextItem::Flag("--count")) => count = true,
            Ok(NextItem::Flag("--json")) => json = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    match validate_list_formatting(custom_format, count, json, AeroObjKind::App) {
        Ok(format) => ParsedCmd::Cmd(CmdArgs::ListApps {
            macos_native_hidden: macos_hidden,
            format,
            output_only_count: count,
            json,
        }),
        Err(e) => ParsedCmd::fail(e),
    }
}

fn parse_list_monitors(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::ListMonitors, args);
    let mut focused: Option<bool> = None;
    let mut mouse: Option<bool> = None;
    let mut custom_format = None;
    let mut count = false;
    let mut json = false;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--focused")) => {
                focused = Some(cur.consume_optional_no());
            }
            Ok(NextItem::Flag("--mouse")) => {
                mouse = Some(cur.consume_optional_no());
            }
            Ok(NextItem::Flag("--format")) => {
                let v = match cur.next_flag_value("--format", "<output-format>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_format_tokens(v) {
                    Ok(toks) => custom_format = Some(toks),
                    Err(e) => {
                        return ParsedCmd::fail(format!("Failed to parse <output-format>. {e}"));
                    }
                }
            }
            Ok(NextItem::Flag("--count")) => count = true,
            Ok(NextItem::Flag("--json")) => json = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    match validate_list_formatting(custom_format, count, json, AeroObjKind::Monitor) {
        Ok(format) => ParsedCmd::Cmd(CmdArgs::ListMonitors {
            focused,
            mouse,
            format,
            output_only_count: count,
            json,
        }),
        Err(e) => ParsedCmd::fail(e),
    }
}

fn parse_list_workspaces(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::ListWorkspaces, args);
    let mut all_alias = false;
    let mut focused_alias = false;
    let mut visible: Option<bool> = None;
    let mut empty: Option<bool> = None;
    let mut monitors: Vec<MonitorIdFilter> = Vec::new();
    let mut custom_format = None;
    let mut count = false;
    let mut json = false;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--all")) => all_alias = true,
            Ok(NextItem::Flag("--focused")) => focused_alias = true,
            Ok(NextItem::Flag("--visible")) => {
                visible = Some(cur.consume_optional_no());
            }
            Ok(NextItem::Flag("--empty")) => {
                empty = Some(cur.consume_optional_no());
            }
            Ok(NextItem::Flag("--monitor")) => {
                let vals = cur.consume_non_flag_values();
                match parse_monitor_id_filters(&vals) {
                    Ok(m) => monitors = m,
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag("--format")) => {
                let v = match cur.next_flag_value("--format", "<output-format>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_format_tokens(v) {
                    Ok(toks) => custom_format = Some(toks),
                    Err(e) => {
                        return ParsedCmd::fail(format!("Failed to parse <output-format>. {e}"));
                    }
                }
            }
            Ok(NextItem::Flag("--count")) => count = true,
            Ok(NextItem::Flag("--json")) => json = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    if !all_alias && !focused_alias && monitors.is_empty() {
        return ParsedCmd::fail("Mandatory option is not specified (--all|--focused|--monitor)");
    }
    let has_filters = visible.is_some() || empty.is_some() || !monitors.is_empty();
    if all_alias && (focused_alias || has_filters) {
        return ParsedCmd::fail("--all conflicts with other filtering options");
    }
    if focused_alias && has_filters {
        return ParsedCmd::fail("--focused conflicts with all other filtering options");
    }
    if all_alias {
        monitors = vec![MonitorIdFilter::All];
    } else if focused_alias {
        monitors = vec![MonitorIdFilter::Focused];
        visible = Some(true);
    }

    match validate_list_formatting(custom_format, count, json, AeroObjKind::Workspace) {
        Ok(format) => ParsedCmd::Cmd(CmdArgs::ListWorkspaces {
            on_monitors: monitors,
            visible,
            empty,
            format,
            output_only_count: count,
            json,
        }),
        Err(e) => ParsedCmd::fail(e),
    }
}

fn parse_list_windows(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::ListWindows, args);
    let mut all_alias = false;
    let mut focused = false;
    let mut monitors = Vec::new();
    let mut workspaces = Vec::new();
    let mut pid: Option<i32> = None;
    let mut app_id: Option<String> = None;
    let mut custom_format = None;
    let mut count = false;
    let mut json = false;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--all")) => all_alias = true,
            Ok(NextItem::Flag("--focused")) => focused = true,
            Ok(NextItem::Flag("--monitor")) => {
                match parse_monitor_id_filters(&cur.consume_non_flag_values()) {
                    Ok(m) => monitors = m,
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag("--workspace")) => {
                match parse_workspace_filters(&cur.consume_non_flag_values()) {
                    Ok(ws) => workspaces = ws,
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag("--pid")) => {
                match cur.next_flag_value("--pid", "<pid>").and_then(|v| {
                    v.parse::<i32>()
                        .map_err(|_| "Can't convert to Int32".to_owned())
                }) {
                    Ok(p) => pid = Some(p),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag("--app-bundle-id")) => {
                match cur.next_flag_value("--app-bundle-id", "<app-bundle-id>") {
                    Ok(v) => app_id = Some(v.to_owned()),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag("--format")) => match cur
                .next_flag_value("--format", "<output-format>")
                .and_then(|v| {
                    parse_format_tokens(v)
                        .map_err(|e| format!("Failed to parse <output-format>. {e}"))
                }) {
                Ok(toks) => custom_format = Some(toks),
                Err(e) => return ParsedCmd::fail(e),
            },
            Ok(NextItem::Flag("--count")) => count = true,
            Ok(NextItem::Flag("--json")) => json = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    if !focused && !all_alias && monitors.is_empty() && workspaces.is_empty() {
        return ParsedCmd::fail(
            "Mandatory option is not specified (--focused|--all|--monitor|--workspace)",
        );
    }
    let has_other_filters =
        !monitors.is_empty() || !workspaces.is_empty() || pid.is_some() || app_id.is_some();
    if all_alias && (focused || has_other_filters) {
        return ParsedCmd::fail(
            "--all conflicts with \"filtering\" flags. Please use '--monitor all' instead of '--all' alias",
        );
    }
    if focused && has_other_filters {
        return ParsedCmd::fail("--focused conflicts with other \"filtering\" flags");
    }
    if all_alias {
        monitors = vec![MonitorIdFilter::All];
    }

    match validate_list_formatting(custom_format, count, json, AeroObjKind::Window) {
        Ok(format) => ParsedCmd::Cmd(CmdArgs::ListWindows {
            monitors,
            focused,
            workspaces,
            pid,
            app_bundle_id: app_id,
            format,
            output_only_count: count,
            json,
        }),
        Err(e) => ParsedCmd::fail(e),
    }
}

fn parse_workspace_filters(vals: &[&str]) -> Result<Vec<WorkspaceFilter>, String> {
    if vals.is_empty() {
        return Err("<workspace>... is mandatory".to_owned());
    }
    let mut out = Vec::with_capacity(vals.len());
    for &raw in vals {
        match raw {
            "visible" => out.push(WorkspaceFilter::Visible),
            "focused" => out.push(WorkspaceFilter::Focused),
            _ => out.push(WorkspaceFilter::Name(
                LogicalWorkspaceName::parse(raw).map_err(|e| e.to_string())?,
            )),
        }
    }
    Ok(out)
}

// --- Group 5: Control, Scripting, Events & Operations ---

fn parse_control_and_ops_cmd(kind: CmdKind, args: &[String]) -> ParsedCmd<CmdArgs> {
    match kind {
        CmdKind::True => parse_no_arg_cmd(kind, args, CmdArgs::True),
        CmdKind::False => parse_no_arg_cmd(kind, args, CmdArgs::False),
        CmdKind::RecoverWindows => parse_no_arg_cmd(kind, args, CmdArgs::RecoverWindows),
        CmdKind::Mode => parse_mode(args),
        CmdKind::Enable => parse_enable(args),
        CmdKind::ReloadConfig => parse_reload_config(args),
        CmdKind::Subscribe => parse_subscribe(args),
        CmdKind::Eval => parse_eval(args),
        CmdKind::Test => parse_test(CmdKind::Test, args),
        CmdKind::TestNot => parse_test(CmdKind::TestNot, args),
        CmdKind::Echo => parse_echo(args),
        CmdKind::RunCallback => parse_run_callback(args),
        CmdKind::TriggerBinding => parse_trigger_binding(args),
        CmdKind::InstallBridge => parse_install_bridge(args),
        _ => ParsedCmd::fail("internal parser dispatch mismatch"),
    }
}

fn parse_mode(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Mode, args);
    let mut mode_id = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && mode_id.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if mode_id.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                mode_id = Some(p.to_owned());
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(target_mode) = mode_id else {
        return ParsedCmd::fail("Argument '<binding-mode>' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::Mode { target_mode })
}

fn parse_enable(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Enable, args);
    let mut fail_if_noop = false;
    let mut target_state = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--fail-if-noop")) => fail_if_noop = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if target_state.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                target_state = match p {
                    "on" => Some(ToggleArg::On),
                    "off" => Some(ToggleArg::Off),
                    "toggle" => Some(ToggleArg::Toggle),
                    _ => {
                        return ParsedCmd::fail(format!(
                            "Can't parse '{p}'. Possible values: (on|off|toggle)"
                        ));
                    }
                };
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(target_state) = target_state else {
        return ParsedCmd::fail("Argument '(on|off|toggle)' is mandatory");
    };
    if fail_if_noop && target_state == ToggleArg::Toggle {
        return ParsedCmd::fail("--fail-if-noop is incompatible with 'toggle' argument");
    }
    ParsedCmd::Cmd(CmdArgs::Enable {
        target_state,
        fail_if_noop,
    })
}

fn parse_reload_config(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::ReloadConfig, args);
    let mut no_gui = false;
    let mut dry_run = false;
    let mut warnings_as_errors = false;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--no-gui")) => no_gui = true,
            Ok(NextItem::Flag("--dry-run")) => dry_run = true,
            Ok(NextItem::Flag("--warnings-as-errors")) => warnings_as_errors = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => return ParsedCmd::fail(format!("Unknown argument '{p}'")),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    ParsedCmd::Cmd(CmdArgs::ReloadConfig {
        no_gui,
        dry_run,
        warnings_as_errors,
    })
}

fn parse_subscribe(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Subscribe, args);
    let mut all_alias = false;
    let mut send_initial = true;
    let mut events = BTreeSet::new();

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--all")) => all_alias = true,
            Ok(NextItem::Flag("--no-send-initial")) => send_initial = false,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                let Some(ev) = ServerEventType::parse(p) else {
                    return ParsedCmd::fail(format!("Unknown event '{p}'"));
                };
                if !events.insert(ev) {
                    return ParsedCmd::fail(format!("Duplicate event '{p}'"));
                }
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    if !all_alias && events.is_empty() {
        return ParsedCmd::fail("Either --all or at least one <event> must be specified");
    }
    if all_alias && !events.is_empty() {
        return ParsedCmd::fail("--all conflicts with specifying individual events");
    }
    let resolved: Vec<ServerEventType> = if all_alias {
        ServerEventType::ALL.to_vec()
    } else {
        events.into_iter().collect()
    };
    ParsedCmd::Cmd(CmdArgs::Subscribe {
        events: resolved,
        send_initial,
    })
}

fn parse_eval(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Eval, args);
    let mut use_stdin = false;
    let mut expr = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--stdin")) => use_stdin = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && expr.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if expr.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                expr = Some(p.to_owned());
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(shell_expr) = expr else {
        return ParsedCmd::fail("Argument '<aerogrid-shell-expr>' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::Eval {
        use_stdin,
        shell_expr,
    })
}

fn parse_test(kind: CmdKind, args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(kind, args);
    let mut positional: Vec<&str> = Vec::new();
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => positional.push(p),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    if positional.len() < 3 {
        return ParsedCmd::fail("test requires '<lhs> <operator> <rhs>'");
    }
    if positional.len() > 3 {
        return ParsedCmd::fail(format!("Unknown argument '{}'", positional[3]));
    }
    let lhs = match parse_single_format_var(positional[0]) {
        Ok(v) => v,
        Err(e) => return ParsedCmd::fail(e),
    };
    let op = match positional[1] {
        "=" => InfixOperator::Equals,
        "~=" => InfixOperator::MatchesRegex,
        other => {
            return ParsedCmd::fail(format!("Can't parse '{other}'. Possible values: (=|~=)"));
        }
    };
    let rhs_tokens = match raw_interpolation_tokens(positional[2], '%') {
        Ok(toks) => toks,
        Err(e) => return ParsedCmd::fail(e),
    };
    let rhs = match rhs_tokens.as_slice() {
        [] => String::new(),
        [InterToken::Literal(lit)] => lit.clone(),
        _ => return ParsedCmd::fail("Right hand side doesn't allow interpolation variables"),
    };
    match kind {
        CmdKind::Test => ParsedCmd::Cmd(CmdArgs::Test { lhs, op, rhs }),
        _ => ParsedCmd::Cmd(CmdArgs::TestNot { lhs, op, rhs }),
    }
}

fn parse_echo(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::Echo, args);
    let mut is_stderr = false;
    let mut window_id = None;
    let mut saw_double_dash = false;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--stderr")) => is_stderr = true,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) => {
                saw_double_dash = true;
                break;
            }
            Ok(NextItem::Pos(other)) => {
                return ParsedCmd::fail(format!("Expected: --. Got: '{other}'"));
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    if !saw_double_dash {
        return ParsedCmd::fail("Argument '--' is mandatory");
    }
    let rest = cur.rest_slice();
    if rest.is_empty() {
        return ParsedCmd::fail("Argument '<string>' is mandatory");
    }
    let mut parsed_args = Vec::with_capacity(rest.len());
    for raw in rest {
        match parse_format_tokens(raw) {
            Ok(toks) => parsed_args.push(toks),
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    ParsedCmd::Cmd(CmdArgs::Echo {
        is_stderr,
        window_id,
        args: parsed_args,
    })
}

fn parse_run_callback(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::RunCallback, args);
    let mut for_every = false;
    let mut window_id = None;
    let mut callback = None;

    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--for-every-window")) => for_every = true,
            Ok(NextItem::Flag("--window-id")) => {
                let v = match cur.next_flag_value("--window-id", "<window-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                match parse_u64_id(v, "window ID") {
                    Ok(id) => window_id = Some(id),
                    Err(e) => return ParsedCmd::fail(e),
                }
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if callback.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                callback = match p {
                    "on-window-detected" => Some(CallbackKind::OnWindowDetected),
                    "on-focus-changed" => Some(CallbackKind::OnFocusChanged),
                    "on-focused-monitor-changed" => Some(CallbackKind::OnFocusedMonitorChanged),
                    _ => return ParsedCmd::fail(format!("Unknown callback '{p}'")),
                };
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }

    if for_every && window_id.is_some() {
        return ParsedCmd::fail("Conflicting flags: --for-every-window, --window-id");
    }
    let Some(callback) = callback else {
        return ParsedCmd::fail("Argument '<callback>' is mandatory");
    };
    if for_every && callback != CallbackKind::OnWindowDetected {
        return ParsedCmd::fail("--for-every-window is only allowed with 'on-window-detected'");
    }
    if window_id.is_some() && callback != CallbackKind::OnWindowDetected {
        return ParsedCmd::fail("--window-id is only allowed with 'on-window-detected'");
    }
    ParsedCmd::Cmd(CmdArgs::RunCallback {
        callback,
        for_every_window: for_every,
        window_id,
    })
}

fn parse_trigger_binding(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::TriggerBinding, args);
    let mut mode: Option<String> = None;
    let mut binding: Option<String> = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--mode")) => {
                let v = match cur.next_flag_value("--mode", "<mode-id>") {
                    Ok(v) => v,
                    Err(e) => return ParsedCmd::fail(e),
                };
                mode = Some(v.to_owned());
            }
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos("--")) if !cur.positional_only && binding.is_none() => {
                cur.positional_only = true;
            }
            Ok(NextItem::Pos(p)) => {
                if binding.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                binding = Some(p.to_owned());
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(mode) = mode else {
        return ParsedCmd::fail("--mode flag is mandatory");
    };
    let Some(binding) = binding else {
        return ParsedCmd::fail("Argument '<binding>' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::TriggerBinding { mode, binding })
}

fn parse_install_bridge(args: &[String]) -> ParsedCmd<CmdArgs> {
    let mut cur = Cursor::new(CmdKind::InstallBridge, args);
    let mut resolve_conflicts = false;
    let mut target = None;
    loop {
        match cur.next_item(false) {
            Ok(NextItem::Help) => return cur.help(),
            Ok(NextItem::End) => break,
            Ok(NextItem::Flag("--resolve-conflicts")) => resolve_conflicts = true,
            Ok(NextItem::Flag(f)) => return ParsedCmd::fail(format!("Unknown flag '{f}'")),
            Ok(NextItem::Pos(p)) => {
                if target.is_some() {
                    return ParsedCmd::fail(format!("Unknown argument '{p}'"));
                }
                target = match p {
                    "gnome" => Some(BridgeTarget::Gnome),
                    "kde" => Some(BridgeTarget::Kde),
                    _ => {
                        return ParsedCmd::fail(format!(
                            "Unknown bridge target '{p}'. Possible values: (gnome|kde)"
                        ));
                    }
                };
            }
            Err(e) => return ParsedCmd::fail(e),
        }
    }
    let Some(target) = target else {
        return ParsedCmd::fail("Argument '(gnome|kde)' is mandatory");
    };
    ParsedCmd::Cmd(CmdArgs::InstallBridge {
        target,
        resolve_conflicts,
    })
}
