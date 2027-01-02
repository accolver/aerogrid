//! Field-level TOML parsers for all 26 upstream root keys + cross-platform extensions.

use std::collections::BTreeMap;

use aero_cli_args::format::{InterToken, raw_interpolation_tokens};
use aero_cli_args::{
    CmdArgs, InfixOperator, LogicalWorkspaceName, MonitorDescription, ParsedCmd, Shell,
    parse_monitor_description, parse_shell_commands, parse_shell_commands_with_description,
};

use crate::keymap::{KeyCode, KeyMappingConfig, KeyPreset, Modifiers, is_valid_key_notation};
use crate::parser::toml_util::{
    DiagnosticSink, LineIndex, TomlNode, TomlTableRef, expected_type_msg, join_index, join_path,
    unknown_key_msg,
};
use crate::schema::{
    AppLaunchRule, DefaultAccordionOrientationConfig, DefaultRootLayoutConfig,
    DefaultRootOrientationConfig, DynamicConfigValue, FocusFollowsMouseConfig, GapsConfig,
    IpcConfig, LegacyWindowMatcher, NewWindowPlacementConfig, PerMonitorValue, TargetOs,
    TargetProfile, WindowDetectedCallback, WindowDetectedMatcher, WindowLaunchLayout,
    WindowLaunchRule, WindowsConfig, WindowsHideStrategy, WindowsHotkeyBackend,
    compile_case_insensitive_regex, is_valid_launch_key,
};

/// Context shared across field parsing calls for one scope (`base` or an `[os.*]` overlay).
pub(super) struct FieldParseCtx<'a> {
    pub(super) lines: &'a LineIndex<'a>,
    pub(super) sink: &'a mut DiagnosticSink,
    pub(super) profile: Option<TargetProfile>,
    pub(super) inherited_env: &'a BTreeMap<String, String>,
    pub(super) allow_empty_string_clear: bool,
}

/// Partial `[gaps]` patch so `[os.*]` overlays only override specified gap edges.
#[derive(Debug, Clone, Default)]
pub(super) struct GapsPatch {
    pub(super) inner_horizontal: Option<DynamicConfigValue<i32>>,
    pub(super) inner_vertical: Option<DynamicConfigValue<i32>>,
    pub(super) outer_left: Option<DynamicConfigValue<i32>>,
    pub(super) outer_right: Option<DynamicConfigValue<i32>>,
    pub(super) outer_top: Option<DynamicConfigValue<i32>>,
    pub(super) outer_bottom: Option<DynamicConfigValue<i32>>,
}

impl GapsPatch {
    pub(super) fn apply_into(&self, target: &mut GapsConfig) {
        if let Some(ref v) = self.inner_horizontal {
            target.inner_horizontal = v.clone();
        }
        if let Some(ref v) = self.inner_vertical {
            target.inner_vertical = v.clone();
        }
        if let Some(ref v) = self.outer_left {
            target.outer_left = v.clone();
        }
        if let Some(ref v) = self.outer_right {
            target.outer_right = v.clone();
        }
        if let Some(ref v) = self.outer_top {
            target.outer_top = v.clone();
        }
        if let Some(ref v) = self.outer_bottom {
            target.outer_bottom = v.clone();
        }
    }
}

/// Partial `[exec]` patch captured from a base or overlay table before profile finalization.
#[derive(Debug, Clone, Default)]
pub(super) struct ExecPatch {
    pub(super) inherit_env_vars: Option<bool>,
    pub(super) env_vars: Option<BTreeMap<String, String>>,
    pub(super) shell: Option<Vec<String>>,
}

/// Partial `[key-mapping]` patch captured from a base or overlay table.
#[derive(Debug, Clone, Default)]
pub(super) struct KeyMappingPatch {
    pub(super) preset: Option<KeyPreset>,
    pub(super) key_notation_to_key_code: BTreeMap<String, KeyCode>,
    pub(super) modifier_aliases: BTreeMap<String, Modifiers>,
    pub(super) use_physical_preset: Option<bool>,
    pub(super) has_key_notation_entries: bool,
}

impl KeyMappingPatch {
    pub(super) fn apply_into(&self, target: &mut KeyMappingConfig) {
        if let Some(p) = self.preset {
            target.preset = p;
        }
        for (k, v) in &self.key_notation_to_key_code {
            target.key_notation_to_key_code.insert(k.clone(), *v);
        }
        for (k, v) in &self.modifier_aliases {
            target.modifier_aliases.insert(k.clone(), *v);
        }
        if let Some(u) = self.use_physical_preset {
            target.use_physical_preset = u;
        }
    }
}

pub(super) fn parse_bool(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<bool> {
    if let Some(v) = node.as_bool() {
        Some(v)
    } else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("bool", node.toml_type()),
        );
        None
    }
}

pub(super) fn parse_i32(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<i32> {
    let Some(raw) = node.as_i64() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("integer", node.toml_type()),
        );
        return None;
    };
    if let Ok(v) = i32::try_from(raw) {
        Some(v)
    } else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            format!("integer {raw} is out of 32-bit signed range"),
        );
        None
    }
}

pub(super) fn parse_string<'a>(
    node: TomlNode<'a>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<&'a str> {
    if let Some(s) = node.as_str() {
        Some(s)
    } else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("string", node.toml_type()),
        );
        None
    }
}

pub(super) fn parse_string_array(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<Vec<String>> {
    let Some(items) = node.as_array() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("array", node.toml_type()),
        );
        return None;
    };
    let mut out = Vec::with_capacity(items.len());
    let mut all_ok = true;
    for (idx, item) in items.into_iter().enumerate() {
        let item_bt = join_index(backtrace, idx);
        if let Some(s) = parse_string(item, &item_bt, ctx) {
            out.push(s.to_owned());
        } else {
            all_ok = false;
        }
    }
    all_ok.then_some(out)
}

pub(super) fn parse_shell_of_commands(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<Shell<CmdArgs>> {
    parse_shell_of_commands_with_description(node, backtrace, ctx).map(|(shell, _)| shell)
}

/// Parses a TOML string or array of shell command strings in a single pass, returning BOTH the
/// typed AST and the canonical upstream `shellOfCommandsDescription` rendered by `aerogrid config`
/// (`ConfigCommand.swift`, `parseCmdArgs.swift:53-60`).
pub(super) fn parse_shell_of_commands_with_description(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<(Shell<CmdArgs>, String)> {
    if let Some(raw_str) = node.as_str() {
        let (shell, desc_shell) = parse_config_cmd_str_with_description(
            raw_str,
            true,
            false,
            backtrace,
            node.span(),
            ctx,
        )?;
        return Some((shell, desc_shell.build_description(&String::clone)));
    }
    if let Some(items) = node.as_array() {
        let mut seq = Vec::with_capacity(items.len());
        let mut desc_nodes: Vec<Shell<String>> = Vec::with_capacity(items.len());
        let mut had_error = false;
        for (idx, elem) in items.into_iter().enumerate() {
            let elem_bt = join_index(backtrace, idx);
            if let Some(raw_str) = elem.as_str() {
                if let Some((cmd, desc_shell)) = parse_config_cmd_str_with_description(
                    raw_str,
                    true,
                    false,
                    &elem_bt,
                    elem.span(),
                    ctx,
                ) {
                    seq.push(cmd);
                    desc_nodes.push(desc_shell);
                } else {
                    had_error = true;
                }
            } else {
                had_error = true;
                ctx.sink.error(
                    &elem_bt,
                    ctx.lines.span_for_range(elem.span()),
                    ctx.profile,
                    expected_type_msg("string", elem.toml_type()),
                );
            }
        }
        if had_error {
            return None;
        }
        let desc_shell = Shell::new_compound(desc_nodes, Shell::Seq);
        let desc = desc_shell.build_description(&String::clone);
        return Some((Shell::new_compound(seq, Shell::Seq), desc));
    }
    ctx.sink.error(
        backtrace,
        ctx.lines.span_for_range(node.span()),
        ctx.profile,
        expected_type_msg("string or array", node.toml_type()),
    );
    None
}

fn parse_config_cmd_str_with_description(
    raw: &str,
    allow_exec_and_forget: bool,
    allow_eval: bool,
    backtrace: &str,
    span: Option<std::ops::Range<usize>>,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<(Shell<CmdArgs>, Shell<String>)> {
    match parse_shell_commands_with_description(raw, allow_exec_and_forget, allow_eval) {
        ParsedCmd::Cmd((shell, desc_shell)) => {
            validate_shell_regexes(&shell, backtrace, span.as_ref(), ctx);
            Some((shell, desc_shell))
        }
        ParsedCmd::Help(msg) | ParsedCmd::Failure { msg, .. } => {
            ctx.sink
                .error(backtrace, ctx.lines.span_for_range(span), ctx.profile, msg);
            None
        }
    }
}

pub(super) fn parse_config_cmd_str(
    raw: &str,
    allow_exec_and_forget: bool,
    allow_eval: bool,
    backtrace: &str,
    span: Option<std::ops::Range<usize>>,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<Shell<CmdArgs>> {
    match parse_shell_commands(raw, allow_exec_and_forget, allow_eval) {
        ParsedCmd::Cmd(shell) => {
            validate_shell_regexes(&shell, backtrace, span.as_ref(), ctx);
            Some(shell)
        }
        ParsedCmd::Help(msg) | ParsedCmd::Failure { msg, .. } => {
            ctx.sink
                .error(backtrace, ctx.lines.span_for_range(span), ctx.profile, msg);
            None
        }
    }
}

fn validate_shell_regexes(
    shell: &Shell<CmdArgs>,
    backtrace: &str,
    span: Option<&std::ops::Range<usize>>,
    ctx: &mut FieldParseCtx<'_>,
) {
    for cmd in shell.flatten() {
        let maybe_regex = match cmd {
            CmdArgs::Test { op, rhs, .. } | CmdArgs::TestNot { op, rhs, .. }
                if *op == InfixOperator::MatchesRegex =>
            {
                Some(rhs.as_str())
            }
            _ => None,
        };
        if let Some(rhs) = maybe_regex
            && let Err(err) = compile_case_insensitive_regex(rhs)
        {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(span.cloned()),
                ctx.profile,
                format!("Invalid regex '{rhs}': {err}"),
            );
        }
    }
}

pub(super) fn parse_layout(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<DefaultRootLayoutConfig> {
    let raw = parse_string(node, backtrace, ctx)?;
    match raw {
        "tiles" | "list" => Some(DefaultRootLayoutConfig::Tiles),
        "accordion" => Some(DefaultRootLayoutConfig::Accordion),
        other => {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                format!("Can't parse layout '{other}'"),
            );
            None
        }
    }
}

pub(super) fn parse_orientation(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<DefaultRootOrientationConfig> {
    let raw = parse_string(node, backtrace, ctx)?;
    match raw {
        "horizontal" => Some(DefaultRootOrientationConfig::Horizontal),
        "vertical" => Some(DefaultRootOrientationConfig::Vertical),
        "auto" => Some(DefaultRootOrientationConfig::Auto),
        other => {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                format!("Can't parse default container orientation '{other}'"),
            );
            None
        }
    }
}

pub(super) fn parse_accordion_orientation(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<DefaultAccordionOrientationConfig> {
    let raw = parse_string(node, backtrace, ctx)?;
    match raw {
        "auto" => Some(DefaultAccordionOrientationConfig::Auto),
        "horizontal" => Some(DefaultAccordionOrientationConfig::Horizontal),
        "vertical" => Some(DefaultAccordionOrientationConfig::Vertical),
        "inherit" => Some(DefaultAccordionOrientationConfig::Inherit),
        other => {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                format!(
                    "Can't parse default-accordion-orientation '{other}' (expected 'auto', 'horizontal', 'vertical', or 'inherit')"
                ),
            );
            None
        }
    }
}

pub(super) fn parse_new_window_placement(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<NewWindowPlacementConfig> {
    let raw = parse_string(node, backtrace, ctx)?;
    match raw {
        "focused" => Some(NewWindowPlacementConfig::Focused),
        "root" => Some(NewWindowPlacementConfig::Root),
        other => {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                format!(
                    "Can't parse new-window-placement '{other}' (expected 'focused' or 'root')"
                ),
            );
            None
        }
    }
}

pub(super) fn parse_persistent_workspaces(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<Vec<LogicalWorkspaceName>> {
    let Some(items) = node.as_array() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("array", node.toml_type()),
        );
        return None;
    };
    let mut out = Vec::with_capacity(items.len());
    let mut has_dup = false;
    let mut all_valid_strings = true;
    for (idx, item) in items.into_iter().enumerate() {
        let elem_bt = join_index(backtrace, idx);
        let Some(raw) = parse_string(item, &elem_bt, ctx) else {
            all_valid_strings = false;
            continue;
        };
        match LogicalWorkspaceName::parse(raw) {
            Ok(ws) => {
                if out.contains(&ws) {
                    has_dup = true;
                } else {
                    out.push(ws);
                }
            }
            Err(err) => {
                ctx.sink.error(
                    &elem_bt,
                    ctx.lines.span_for_range(item.span()),
                    ctx.profile,
                    err.to_string(),
                );
            }
        }
    }
    if !all_valid_strings {
        return None;
    }
    if has_dup {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            "Contains duplicated workspace names",
        );
        return None;
    }
    Some(out)
}

pub(super) fn parse_deprecated_after_login_command(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) {
    if let Some(arr) = node.as_array()
        && arr.is_empty()
    {
        return;
    }
    ctx.sink.error(
        backtrace,
        ctx.lines.span_for_range(node.span()),
        ctx.profile,
        "after-login-command is deprecated since AeroSpace 0.19.0. https://github.com/nikitabobko/AeroSpace/issues/1482",
    );
}

pub(super) fn parse_deprecated_startup_layout(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) {
    let Some(raw) = parse_string(node, backtrace, ctx) else {
        return;
    };
    if raw != "smart" {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            "'non-empty-workspaces-root-containers-layout-on-startup' is deprecated. Please drop it from your config",
        );
    }
}

pub(super) fn parse_deprecated_indent(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) {
    ctx.sink.error(
        backtrace,
        ctx.lines.span_for_range(node.span()),
        ctx.profile,
        "Deprecated. Please drop it from the config. See https://github.com/nikitabobko/AeroSpace/issues/96",
    );
}

pub(super) fn parse_gaps(
    node: TomlNode<'_>,
    backtrace: &str,
    target: &mut GapsPatch,
    ctx: &mut FieldParseCtx<'_>,
) {
    let Some(table) = require_non_empty_table(node, backtrace, ctx) else {
        return;
    };
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "inner" => parse_gaps_inner(val, &bt, target, ctx),
            "outer" => parse_gaps_outer(val, &bt, target, ctx),
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, &["inner", "outer"]),
            ),
        }
    }
}

fn parse_gaps_inner(
    node: TomlNode<'_>,
    backtrace: &str,
    target: &mut GapsPatch,
    ctx: &mut FieldParseCtx<'_>,
) {
    let Some(table) = require_non_empty_table(node, backtrace, ctx) else {
        return;
    };
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "horizontal" => {
                if let Some(v) = parse_dynamic_i32(val, &bt, ctx) {
                    target.inner_horizontal = Some(v);
                }
            }
            "vertical" => {
                if let Some(v) = parse_dynamic_i32(val, &bt, ctx) {
                    target.inner_vertical = Some(v);
                }
            }
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, &["horizontal", "vertical"]),
            ),
        }
    }
}

fn parse_gaps_outer(
    node: TomlNode<'_>,
    backtrace: &str,
    target: &mut GapsPatch,
    ctx: &mut FieldParseCtx<'_>,
) {
    let Some(table) = require_non_empty_table(node, backtrace, ctx) else {
        return;
    };
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "left" => {
                if let Some(v) = parse_dynamic_i32(val, &bt, ctx) {
                    target.outer_left = Some(v);
                }
            }
            "right" => {
                if let Some(v) = parse_dynamic_i32(val, &bt, ctx) {
                    target.outer_right = Some(v);
                }
            }
            "top" => {
                if let Some(v) = parse_dynamic_i32(val, &bt, ctx) {
                    target.outer_top = Some(v);
                }
            }
            "bottom" => {
                if let Some(v) = parse_dynamic_i32(val, &bt, ctx) {
                    target.outer_bottom = Some(v);
                }
            }
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, &["left", "right", "top", "bottom"]),
            ),
        }
    }
}

fn parse_dynamic_i32(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<DynamicConfigValue<i32>> {
    if node.as_i64().is_some() {
        return parse_i32(node, backtrace, ctx).map(DynamicConfigValue::Constant);
    }
    let Some(arr) = node.as_array() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            format!(
                "Unsupported type: {}, expected: integer or array",
                node.toml_type()
            ),
        );
        return None;
    };
    if arr.is_empty() {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            "The array must not be empty",
        );
        return None;
    }
    let (&last, rule_nodes) = arr.split_last()?;
    let Some(default_i64) = last.as_i64() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(last.span()),
            ctx.profile,
            "The last item in the array must be of type integer",
        );
        return None;
    };
    let Ok(default_val) = i32::try_from(default_i64) else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(last.span()),
            ctx.profile,
            format!("integer {default_i64} is out of 32-bit signed range"),
        );
        return None;
    };
    if rule_nodes.is_empty() {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            "The array must contain at least one monitor pattern",
        );
        return None;
    }
    let mut rules = Vec::with_capacity(rule_nodes.len());
    for (idx, rule_node) in rule_nodes.iter().copied().enumerate() {
        let rule_bt = join_index(backtrace, idx);
        if let Some(rule) = parse_per_monitor_i32(rule_node, &rule_bt, ctx) {
            rules.push(rule);
        }
    }
    Some(DynamicConfigValue::PerMonitor {
        rules,
        default: default_val,
    })
}

fn parse_per_monitor_i32(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<PerMonitorValue<i32>> {
    let (mon_key, _mon_span, mon_node) =
        unwrap_single_key_table(node, Some("monitor"), backtrace, ctx)?;
    let mon_bt = join_path(backtrace, mon_key);
    let (pat_key, pat_span, val_node) = unwrap_single_key_table(mon_node, None, &mon_bt, ctx)?;
    let pat_bt = join_path(&mon_bt, pat_key);
    let desc = parse_and_validate_monitor_desc(
        pat_key,
        &pat_bt,
        pat_span.or_else(|| mon_node.span()),
        ctx,
    )?;
    let val = parse_i32(val_node, &pat_bt, ctx)?;
    Some(PerMonitorValue::new(desc, val))
}

fn unwrap_single_key_table<'a>(
    node: TomlNode<'a>,
    expected_key: Option<&str>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<(&'a str, Option<std::ops::Range<usize>>, TomlNode<'a>)> {
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return None;
    };
    let mut entries = table.entries();
    let single_err = match expected_key {
        Some(k) => format!("The table is expected to have a single key '{k}'"),
        None => "The table is expected to have a single key".to_owned(),
    };
    if entries.len() != 1 {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            single_err,
        );
        return None;
    }
    let (actual_key, key_span, val) = entries.remove(0);
    if let Some(exp) = expected_key
        && actual_key != exp
    {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            single_err,
        );
        return None;
    }
    Some((actual_key, key_span, val))
}

pub(super) fn parse_workspace_defaults(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> BTreeMap<LogicalWorkspaceName, String> {
    let mut defaults = BTreeMap::new();
    let Some(table) = require_table(node, backtrace, ctx) else {
        return defaults;
    };
    for (name, span, value) in table.entries() {
        let path = join_path(backtrace, name);
        let Some(id) = parse_string(value, &path, ctx) else {
            continue;
        };
        match LogicalWorkspaceName::parse(name) {
            Ok(ws) if id.is_empty() || aero_platform::MonitorInfo::valid_output_id(id) => {
                defaults.insert(ws, id.to_owned());
            }
            _ => ctx.sink.error(
                &path,
                ctx.lines.span_for_range(span),
                ctx.profile,
                "invalid workspace or monitor identifier",
            ),
        }
    }
    defaults
}

pub(super) fn parse_workspace_labels(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    let Some(table) = require_table(node, backtrace, ctx) else {
        return labels;
    };
    for (name, span, value) in table.entries() {
        let path = join_path(backtrace, name);
        if let Err(err) = LogicalWorkspaceName::parse(name) {
            ctx.sink.error(
                &path,
                ctx.lines.span_for_range(span),
                ctx.profile,
                err.to_string(),
            );
        } else if let Some(label) = parse_string(value, &path, ctx) {
            labels.insert(name.to_owned(), label.to_owned());
        }
    }
    labels
}

pub(super) fn parse_app_launch(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> BTreeMap<String, AppLaunchRule> {
    let mut rules = BTreeMap::new();
    let Some(table) = require_table(node, backtrace, ctx) else {
        return rules;
    };
    for (id, span, entry) in table.entries() {
        let path = join_path(backtrace, id);
        if !is_valid_launch_key(id) {
            ctx.sink.error(
                &path,
                ctx.lines.span_for_range(span),
                ctx.profile,
                "invalid app ID",
            );
            continue;
        }
        let Some(fields) = require_table(entry, &path, ctx) else {
            continue;
        };
        let mut rule = AppLaunchRule::default();
        for (key, key_span, value) in fields.entries() {
            let field = join_path(&path, key);
            match key {
                "floating" => rule.floating = parse_bool(value, &field, ctx).unwrap_or_default(),
                "workspace" => rule.workspace = parse_launch_workspace(value, &field, ctx),
                other => ctx.sink.error(
                    &field,
                    ctx.lines.span_for_range(key_span),
                    ctx.profile,
                    unknown_key_msg(other, false, &["floating", "workspace"]),
                ),
            }
        }
        rules.insert(id.to_owned(), rule);
    }
    rules
}

fn parse_launch_workspace(
    node: TomlNode<'_>,
    path: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<LogicalWorkspaceName> {
    let raw = parse_string(node, path, ctx)?;
    match LogicalWorkspaceName::parse(raw) {
        Ok(name) => Some(name),
        Err(err) => {
            ctx.sink.error(
                path,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                err.to_string(),
            );
            None
        }
    }
}

pub(super) fn parse_window_launch(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> BTreeMap<String, BTreeMap<String, WindowLaunchRule>> {
    let mut rules = BTreeMap::new();
    let Some(apps) = require_table(node, backtrace, ctx) else {
        return rules;
    };
    for (id, span, app) in apps.entries() {
        let path = join_path(backtrace, id);
        if !is_valid_launch_key(id) {
            ctx.sink.error(
                &path,
                ctx.lines.span_for_range(span),
                ctx.profile,
                "invalid app ID",
            );
            continue;
        }
        let Some(titles) = require_table(app, &path, ctx) else {
            continue;
        };
        let mut entries = BTreeMap::new();
        for (title, title_span, entry) in titles.entries() {
            let pair_path = join_path(&path, title);
            if !is_valid_launch_key(title) {
                ctx.sink.error(
                    &pair_path,
                    ctx.lines.span_for_range(title_span),
                    ctx.profile,
                    "invalid window title",
                );
                continue;
            }
            if let Some(rule) = parse_window_launch_rule(entry, &pair_path, ctx) {
                entries.insert(title.to_owned(), rule);
            }
        }
        if !entries.is_empty() {
            rules.insert(id.to_owned(), entries);
        }
    }
    rules
}

fn parse_window_launch_rule(
    node: TomlNode<'_>,
    path: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<WindowLaunchRule> {
    let fields = require_table(node, path, ctx)?;
    let errors_before = ctx.sink.errors.len();
    let mut rule = WindowLaunchRule::default();
    if fields.get("layout").is_none() {
        ctx.sink.error(
            join_path(path, "layout"),
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            "missing required layout",
        );
    }
    for (key, key_span, value) in fields.entries() {
        let field = join_path(path, key);
        match key {
            "layout" => match parse_string(value, &field, ctx) {
                Some("default") => rule.layout = WindowLaunchLayout::Default,
                Some("tiling") => rule.layout = WindowLaunchLayout::Tiling,
                Some("floating") => rule.layout = WindowLaunchLayout::Floating,
                Some(_) => ctx.sink.error(
                    &field,
                    ctx.lines.span_for_range(value.span()),
                    ctx.profile,
                    "expected 'default', 'tiling' or 'floating'",
                ),
                None => (),
            },
            "workspace" => {
                rule.workspace =
                    parse_launch_workspace(value, &field, ctx).map(|name| name.as_str().to_owned());
            }
            other => ctx.sink.error(
                &field,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, &["layout", "workspace"]),
            ),
        }
    }
    (ctx.sink.errors.len() == errors_before).then_some(rule)
}

pub(super) fn parse_workspace_to_monitor_assignment(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<BTreeMap<LogicalWorkspaceName, Vec<MonitorDescription>>> {
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return None;
    };
    let mut out = BTreeMap::new();
    for (ws_raw, key_span, val) in table.entries() {
        let ws_bt = join_path(backtrace, ws_raw);
        let ws = match LogicalWorkspaceName::parse(ws_raw) {
            Ok(w) => w,
            Err(err) => {
                ctx.sink.error(
                    &ws_bt,
                    ctx.lines.span_for_range(key_span),
                    ctx.profile,
                    err.to_string(),
                );
                continue;
            }
        };
        let descs = parse_monitor_descriptions(val, &ws_bt, ctx);
        out.insert(ws, descs);
    }
    Some(out)
}

fn parse_monitor_descriptions(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Vec<MonitorDescription> {
    if let Some(arr) = node.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for (idx, elem) in arr.into_iter().enumerate() {
            let elem_bt = join_index(backtrace, idx);
            if let Some(desc) = parse_monitor_desc_node(elem, &elem_bt, ctx) {
                out.push(desc);
            }
        }
        return out;
    }
    parse_monitor_desc_node(node, backtrace, ctx)
        .into_iter()
        .collect()
}

fn parse_monitor_desc_node(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<MonitorDescription> {
    let raw = if let Some(s) = node.as_str() {
        s.to_owned()
    } else if let Some(i) = node.as_i64() {
        i.to_string()
    } else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("string or integer", node.toml_type()),
        );
        return None;
    };
    parse_and_validate_monitor_desc(&raw, backtrace, node.span(), ctx)
}

fn parse_and_validate_monitor_desc(
    raw: &str,
    backtrace: &str,
    span: Option<std::ops::Range<usize>>,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<MonitorDescription> {
    match parse_monitor_description(raw) {
        Ok(desc) => {
            if let MonitorDescription::Pattern(ref pat) = desc
                && let Err(err) = compile_case_insensitive_regex(pat)
            {
                ctx.sink.error(
                    backtrace,
                    ctx.lines.span_for_range(span),
                    ctx.profile,
                    format!("Invalid regex '{pat}': {err}"),
                );
                return None;
            }
            Some(desc)
        }
        Err(err) => {
            ctx.sink
                .error(backtrace, ctx.lines.span_for_range(span), ctx.profile, err);
            None
        }
    }
}

pub(super) fn parse_focus_follows_mouse(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<FocusFollowsMouseConfig> {
    let table = require_non_empty_table(node, backtrace, ctx)?;
    let mut cfg = FocusFollowsMouseConfig::default();
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "enabled" => {
                if let Some(b) = parse_bool(val, &bt, ctx) {
                    cfg.enabled = b;
                }
            }
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, &["enabled"]),
            ),
        }
    }
    Some(cfg)
}

pub(super) fn parse_ipc(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<IpcConfig> {
    let table = require_non_empty_table(node, backtrace, ctx)?;
    let mut cfg = IpcConfig::default();
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "require-session-token" => {
                if let Some(b) = parse_bool(val, &bt, ctx) {
                    cfg.require_session_token = b;
                }
            }
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, &["require-session-token"]),
            ),
        }
    }
    Some(cfg)
}

pub(super) fn parse_exec(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<ExecPatch> {
    let table = require_non_empty_table(node, backtrace, ctx)?;
    let mut patch = ExecPatch::default();
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "inherit-env-vars" => {
                if let Some(b) = parse_bool(val, &bt, ctx) {
                    patch.inherit_env_vars = Some(b);
                }
            }
            "env-vars" => {
                if let Some(map) = parse_exec_env_vars(val, &bt, ctx) {
                    patch.env_vars = Some(map);
                }
            }
            "shell" => {
                if let Some(argv) = parse_string_array(val, &bt, ctx) {
                    if argv.is_empty() {
                        ctx.sink.error(
                            &bt,
                            ctx.lines.span_for_range(val.span()),
                            ctx.profile,
                            "exec.shell must not be empty",
                        );
                    } else {
                        patch.shell = Some(argv);
                    }
                }
            }
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, &["inherit-env-vars", "env-vars", "shell"]),
            ),
        }
    }
    Some(patch)
}

fn parse_exec_env_vars(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<BTreeMap<String, String>> {
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return None;
    };
    let entries = table.entries();
    let mutated_keys: Vec<&str> = entries.iter().map(|(k, _, _)| *k).collect();
    let base_env: BTreeMap<String, String> = ctx
        .inherited_env
        .iter()
        .filter(|(k, _)| !mutated_keys.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut out = BTreeMap::new();
    for (key, key_span, val) in entries {
        let bt = join_path(backtrace, key);
        if key == "PWD" {
            ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                "Changing 'PWD' is not allowed",
            );
            continue;
        }
        let Some(raw_str) = parse_string(val, &bt, ctx) else {
            continue;
        };
        let mut allowed_env = base_env.clone();
        if let Some(orig) = ctx.inherited_env.get(key) {
            allowed_env.insert(key.to_owned(), orig.clone());
        }
        match interpolate_env(raw_str, &allowed_env) {
            Ok(expanded) => {
                out.insert(key.to_owned(), expanded);
            }
            Err(errs) => {
                for err in errs {
                    ctx.sink
                        .error(&bt, ctx.lines.span_for_range(val.span()), ctx.profile, err);
                }
            }
        }
    }
    Some(out)
}

fn interpolate_env(raw: &str, env: &BTreeMap<String, String>) -> Result<String, Vec<String>> {
    let tokens = raw_interpolation_tokens(raw, '$').map_err(|e| vec![e])?;
    let mut out = String::with_capacity(raw.len());
    let mut errs = Vec::new();
    for tok in tokens {
        match tok {
            InterToken::Literal(s) => out.push_str(&s),
            InterToken::InterVar(var) => {
                if let Some(v) = env.get(&var) {
                    out.push_str(v);
                } else {
                    errs.push(format!(
                        "Env variable '{var}' isn't presented in AeroGrid.app env vars, or not available for interpolation (because it's mutated)"
                    ));
                }
            }
        }
    }
    if errs.is_empty() { Ok(out) } else { Err(errs) }
}

pub(super) fn parse_key_mapping(
    node: TomlNode<'_>,
    backtrace: &str,
    allow_linux_physical_preset: bool,
    ctx: &mut FieldParseCtx<'_>,
) -> KeyMappingPatch {
    let mut patch = KeyMappingPatch::default();
    let Some(table) = require_non_empty_table(node, backtrace, ctx) else {
        return patch;
    };
    let valid_keys: &[&str] = if allow_linux_physical_preset {
        &[
            "preset",
            "key-notation-to-key-code",
            "modifier-aliases",
            "use-physical-preset",
        ]
    } else {
        &["preset", "key-notation-to-key-code", "modifier-aliases"]
    };
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "preset" => {
                if let Some(raw) = parse_string(val, &bt, ctx) {
                    if let Some(p) = KeyPreset::parse(raw) {
                        patch.preset = Some(p);
                    } else {
                        ctx.sink.error(
                            &bt,
                            ctx.lines.span_for_range(val.span()),
                            ctx.profile,
                            format!("Can't parse '{raw}'. Possible values: qwerty|dvorak|colemak"),
                        );
                    }
                }
            }
            "key-notation-to-key-code" => {
                let map = parse_key_notation_to_key_code(val, &bt, ctx);
                if !map.is_empty() {
                    patch.has_key_notation_entries = true;
                }
                patch.key_notation_to_key_code.extend(map);
            }
            "modifier-aliases" => {
                patch
                    .modifier_aliases
                    .extend(parse_modifier_aliases(val, &bt, ctx));
            }
            "use-physical-preset" if allow_linux_physical_preset => {
                if let Some(b) = parse_bool(val, &bt, ctx) {
                    patch.use_physical_preset = Some(b);
                }
            }
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, valid_keys),
            ),
        }
    }
    patch
}

fn parse_key_notation_to_key_code(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> BTreeMap<String, KeyCode> {
    let mut out = BTreeMap::new();
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return out;
    };
    for (key, key_span, val) in table.entries() {
        if !is_valid_key_notation(key) {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                format!("'{key}' is invalid key notation"),
            );
            continue;
        }
        let bt = join_path(backtrace, key);
        if let Some(raw_code) = parse_string(val, &bt, ctx) {
            if let Some(code) = KeyCode::parse_qwerty(raw_code) {
                out.insert(key.to_owned(), code);
            } else {
                ctx.sink.error(
                    &bt,
                    ctx.lines.span_for_range(val.span()),
                    ctx.profile,
                    format!("'{raw_code}' is invalid key code"),
                );
            }
        }
    }
    out
}

fn parse_modifier_aliases(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> BTreeMap<String, Modifiers> {
    let mut out = BTreeMap::new();
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return out;
    };
    for (alias, key_span, val) in table.entries() {
        let bt = join_path(backtrace, alias);
        if !is_valid_key_notation(alias) {
            ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                format!("'{alias}' is invalid modifier alias name"),
            );
            continue;
        }
        if let Some(raw_mods) = parse_string(val, &bt, ctx) {
            match KeyMappingConfig::parse_modifier_alias_value(raw_mods) {
                Ok(mods) => {
                    out.insert(alias.to_owned(), mods);
                }
                Err(err) => {
                    ctx.sink
                        .error(&bt, ctx.lines.span_for_range(val.span()), ctx.profile, err);
                }
            }
        }
    }
    out
}

pub(super) fn parse_on_window_detected_array(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Vec<WindowDetectedCallback> {
    let Some(arr) = node.as_array() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("array", node.toml_type()),
        );
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, elem) in arr.into_iter().enumerate() {
        let bt = join_index(backtrace, idx);
        if let Some(cb) = parse_window_detected_callback(elem, &bt, ctx) {
            out.push(cb);
        }
    }
    out
}

fn parse_window_detected_callback(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<WindowDetectedCallback> {
    let mut local_sink = DiagnosticSink::default();
    let mut local_ctx = FieldParseCtx {
        lines: ctx.lines,
        sink: &mut local_sink,
        profile: ctx.profile,
        inherited_env: ctx.inherited_env,
        allow_empty_string_clear: ctx.allow_empty_string_clear,
    };

    let Some(table) = require_non_empty_table(node, backtrace, &mut local_ctx) else {
        ctx.sink.append_all(local_sink);
        return None;
    };

    let mut matcher: Option<WindowDetectedMatcher> = None;
    let mut check_further = false;
    let mut run: Option<Shell<CmdArgs>> = None;
    let mut os_filter: Vec<TargetOs> = Vec::new();

    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "if" => matcher = Some(parse_window_matcher(val, &bt, &mut local_ctx)),
            "check-further-callbacks" => {
                if let Some(b) = parse_bool(val, &bt, &mut local_ctx) {
                    check_further = b;
                }
            }
            "run" => {
                run =
                    Some(parse_shell_of_commands(val, &bt, &mut local_ctx).unwrap_or(Shell::Empty));
            }
            "os" => os_filter = parse_os_filter(val, &bt, &mut local_ctx),
            other => local_ctx.sink.error(
                &bt,
                local_ctx.lines.span_for_range(key_span),
                local_ctx.profile,
                unknown_key_msg(
                    other,
                    false,
                    &["if", "check-further-callbacks", "run", "os"],
                ),
            ),
        }
    }

    let resolved_matcher = matcher.unwrap_or(WindowDetectedMatcher::Command(Shell::Empty));
    if resolved_matcher == WindowDetectedMatcher::Command(Shell::Empty) && !check_further {
        local_ctx.sink.error(
            backtrace,
            local_ctx.lines.span_for_range(node.span()),
            local_ctx.profile,
            "Omitting 'if' is error prone. You can use `if = 'true'` to preserve the previous behavior.\nBut heads up! You may have missed 'check-further-callbacks = true'",
        );
    }
    if run.is_none() {
        local_ctx.sink.error(
            backtrace,
            local_ctx.lines.span_for_range(node.span()),
            local_ctx.profile,
            "'run' is mandatory key",
        );
    }

    let has_errors = !local_sink.errors.is_empty();
    ctx.sink.append_all(local_sink);
    if has_errors {
        return None;
    }

    Some(WindowDetectedCallback {
        matcher: resolved_matcher,
        check_further_callbacks: check_further,
        run: run.unwrap_or(Shell::Empty),
        os_filter,
    })
}

fn parse_window_matcher(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> WindowDetectedMatcher {
    if let Some(raw_str) = node.as_str() {
        let shell = parse_config_cmd_str(raw_str, false, false, backtrace, node.span(), ctx)
            .unwrap_or(Shell::Empty);
        return WindowDetectedMatcher::Command(shell);
    }
    if let Some(table) = node.as_table() {
        if table.is_empty() {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                "empty table is not allowed here",
            );
            return WindowDetectedMatcher::Legacy(LegacyWindowMatcher::default());
        }
        return WindowDetectedMatcher::Legacy(parse_legacy_window_matcher(table, backtrace, ctx));
    }
    ctx.sink.error(
        backtrace,
        ctx.lines.span_for_range(node.span()),
        ctx.profile,
        expected_type_msg("string", node.toml_type()),
    );
    WindowDetectedMatcher::Command(Shell::Empty)
}

fn parse_legacy_window_matcher(
    table: TomlTableRef<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> LegacyWindowMatcher {
    const VALID: &[&str] = &[
        "app-id",
        "workspace",
        "app-name-regex-substring",
        "window-title-regex-substring",
        "during-aerospace-startup",
    ];
    let mut out = LegacyWindowMatcher::default();
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "app-id" => out.app_id = parse_string(val, &bt, ctx).map(str::to_owned),
            "workspace" => out.workspace = parse_string(val, &bt, ctx).map(str::to_owned),
            "app-name-regex-substring" => {
                out.app_name_regex_substring = parse_case_insensitive_regex(val, &bt, ctx);
            }
            "window-title-regex-substring" => {
                out.window_title_regex_substring = parse_case_insensitive_regex(val, &bt, ctx);
            }
            "during-aerospace-startup" => {
                out.during_aerospace_startup = parse_bool(val, &bt, ctx);
            }
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, VALID),
            ),
        }
    }
    out
}

fn parse_case_insensitive_regex(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<String> {
    let raw = parse_string(node, backtrace, ctx)?;
    if let Err(err) = compile_case_insensitive_regex(raw) {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            format!("Invalid regex '{raw}': {err}"),
        );
        return None;
    }
    Some(raw.to_owned())
}

fn parse_os_filter(
    node: TomlNode<'_>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Vec<TargetOs> {
    let mut out = Vec::new();
    if let Some(raw) = node.as_str() {
        if let Some(os) = TargetOs::parse(raw) {
            out.push(os);
        } else {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                format!("Invalid target OS '{raw}'. Expected: macos|linux|windows"),
            );
        }
        return out;
    }
    if let Some(arr) = node.as_array() {
        if arr.is_empty() {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                "'os' array must not be empty",
            );
            return out;
        }
        for (idx, item) in arr.into_iter().enumerate() {
            let bt = join_index(backtrace, idx);
            if let Some(raw) = parse_string(item, &bt, ctx) {
                if let Some(os) = TargetOs::parse(raw) {
                    if !out.contains(&os) {
                        out.push(os);
                    }
                } else {
                    ctx.sink.error(
                        &bt,
                        ctx.lines.span_for_range(item.span()),
                        ctx.profile,
                        format!("Invalid target OS '{raw}'. Expected: macos|linux|windows"),
                    );
                }
            }
        }
        return out;
    }
    ctx.sink.error(
        backtrace,
        ctx.lines.span_for_range(node.span()),
        ctx.profile,
        expected_type_msg("string or array", node.toml_type()),
    );
    out
}

pub(super) fn parse_windows_extension_key(
    key: &str,
    val: TomlNode<'_>,
    backtrace: &str,
    target: &mut WindowsConfig,
    ctx: &mut FieldParseCtx<'_>,
) -> bool {
    match key {
        "hide-strategy" => {
            if let Some(raw) = parse_string(val, backtrace, ctx) {
                match raw {
                    "cloak" => target.hide_strategy = WindowsHideStrategy::Cloak,
                    "minimize" => target.hide_strategy = WindowsHideStrategy::Minimize,
                    "hide" => target.hide_strategy = WindowsHideStrategy::Hide,
                    other => ctx.sink.error(
                        backtrace,
                        ctx.lines.span_for_range(val.span()),
                        ctx.profile,
                        format!(
                            "Invalid Windows hide-strategy '{other}'. Expected: cloak|minimize|hide"
                        ),
                    ),
                }
            }
            true
        }
        "hotkey-backend" => {
            if let Some(raw) = parse_string(val, backtrace, ctx) {
                match raw {
                    "low-level-hook" => target.hotkey_backend = WindowsHotkeyBackend::LowLevelHook,
                    "register-hotkey" => {
                        target.hotkey_backend = WindowsHotkeyBackend::RegisterHotkey;
                    }
                    other => ctx.sink.error(
                        backtrace,
                        ctx.lines.span_for_range(val.span()),
                        ctx.profile,
                        format!("Invalid Windows hotkey-backend '{other}'. Expected: low-level-hook|register-hotkey"),
                    ),
                }
            }
            true
        }
        "mask-key-vk" => {
            if let Some(raw) = parse_i32(val, backtrace, ctx) {
                if let Ok(vk) = u8::try_from(raw) {
                    target.mask_key_vk = vk;
                } else {
                    ctx.sink.error(
                        backtrace,
                        ctx.lines.span_for_range(val.span()),
                        ctx.profile,
                        format!("mask-key-vk {raw} must be in 0..=255"),
                    );
                }
            }
            true
        }
        _ => false,
    }
}

fn require_table<'a>(
    node: TomlNode<'a>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<TomlTableRef<'a>> {
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return None;
    };
    Some(table)
}

pub(super) fn require_non_empty_table<'a>(
    node: TomlNode<'a>,
    backtrace: &str,
    ctx: &mut FieldParseCtx<'_>,
) -> Option<TomlTableRef<'a>> {
    let table = require_table(node, backtrace, ctx)?;
    if table.is_empty() {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(table.span()),
            ctx.profile,
            "empty table is not allowed here",
        );
        return None;
    }
    Some(table)
}
