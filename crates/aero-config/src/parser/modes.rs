//! Mode & hotkey binding parser plus sequential 5-step `[os.*]` `unbind` + `modifier-aliases`
//! overlay resolution (TDD.md §4.3).

use std::collections::{BTreeMap, BTreeSet};

use aero_cli_args::{CmdArgs, Shell};

use crate::keymap::{CompiledBinding, KeyMappingConfig, ModeConfig, format_canonical_key_id};
use crate::parser::fields::{
    FieldParseCtx, parse_bool, parse_shell_of_commands_with_description, parse_string,
};
use crate::parser::toml_util::{
    DiagnosticSink, TomlNode, expected_type_msg, join_index, join_path, unknown_key_msg,
};
use crate::schema::{SourceSpan, TargetProfile};

/// Single raw binding declaration preserved with source location for sequential overlay re-resolution.
#[derive(Debug, Clone)]
pub(super) struct RawBindingEntry {
    pub(super) raw_notation: String,
    pub(super) commands: Shell<CmdArgs>,
    pub(super) commands_description: String,
    pub(super) span: Option<SourceSpan>,
    pub(super) backtrace: String,
}

/// Unbind specification inside an `[os.*]` overlay mode table.
#[derive(Debug, Clone)]
pub(super) struct RawUnbindEntry {
    pub(super) raw_notation: String,
    pub(super) span: Option<SourceSpan>,
    pub(super) backtrace: String,
}

/// Raw parsed table for a single `[mode.<name>]` in either base or an `[os.*]` overlay.
#[derive(Debug, Clone, Default)]
pub(super) struct RawModeLayer {
    pub(super) clear_bindings: bool,
    pub(super) unbind_list: Vec<RawUnbindEntry>,
    /// Keys explicitly set to `""` (exact empty string) in merged-defaults mode to clear
    /// inherited default bindings without triggering `[os.*]` unmatched-unbind warnings.
    pub(super) clear_list: Vec<RawUnbindEntry>,
    pub(super) has_empty_binding_table: bool,
    pub(super) empty_binding_span: Option<SourceSpan>,
    pub(super) empty_binding_backtrace: String,
    pub(super) bindings: Vec<RawBindingEntry>,
}

/// Raw parsed `[mode]` section from one layer (base or overlay).
#[derive(Debug, Clone, Default)]
pub(super) struct RawModesLayer {
    pub(super) modes_declared: bool,
    pub(super) modes_span: Option<SourceSpan>,
    pub(super) modes_backtrace: String,
    pub(super) modes: BTreeMap<String, RawModeLayer>,
}

impl RawModesLayer {
    /// Clears all source spans so embedded `DEFAULT_CONFIG_TOML` line numbers never leak into
    /// user config diagnostics when a user's `[key-mapping]` collides with inherited defaults.
    pub(super) fn strip_spans(&mut self) {
        self.modes_span = None;
        for mode in self.modes.values_mut() {
            mode.empty_binding_span = None;
            for entry in &mut mode.bindings {
                entry.span = None;
            }
            for entry in &mut mode.unbind_list {
                entry.span = None;
            }
            for entry in &mut mode.clear_list {
                entry.span = None;
            }
        }
    }
}

/// Parses a `[mode]` table at either top-level (`is_overlay = false`) or inside `[os.*]` (`is_overlay = true`).
pub(super) fn parse_modes_layer(
    node: TomlNode<'_>,
    backtrace: &str,
    is_overlay: bool,
    ctx: &mut FieldParseCtx<'_>,
) -> RawModesLayer {
    let mut layer = RawModesLayer {
        modes_declared: true,
        modes_span: ctx.lines.span_for_range(node.span()),
        modes_backtrace: backtrace.to_owned(),
        modes: BTreeMap::new(),
    };
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return layer;
    };
    for (mode_name, _key_span, val) in table.entries() {
        let mode_bt = join_path(backtrace, mode_name);
        let parsed = parse_single_mode(val, &mode_bt, mode_name, is_overlay, ctx);
        layer.modes.insert(mode_name.to_owned(), parsed);
    }
    layer
}

fn parse_single_mode(
    node: TomlNode<'_>,
    backtrace: &str,
    mode_name: &str,
    is_overlay: bool,
    ctx: &mut FieldParseCtx<'_>,
) -> RawModeLayer {
    let mut out = RawModeLayer::default();
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return out;
    };
    if table.is_empty() {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(table.span()),
            ctx.profile,
            format!("empty table is not allowed here. Please use 'mode.{mode_name}.binding = {{}}' instead"),
        );
        return out;
    }

    let valid_keys: &[&str] = if is_overlay {
        &["binding", "unbind", "clear-bindings"]
    } else {
        &["binding"]
    };

    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "binding" => parse_mode_bindings(val, &bt, &mut out, ctx),
            "unbind" if is_overlay => parse_mode_unbind(val, &bt, &mut out, ctx),
            "unbind" => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                "mode.<name>.unbind is only allowed inside [os.*] overlays; use `key = []` to grab and swallow a shortcut",
            ),
            "clear-bindings" if is_overlay => {
                if let Some(b) = parse_bool(val, &bt, ctx) {
                    out.clear_bindings |= b;
                }
            }
            "clear-bindings" => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                "mode.<name>.clear-bindings is only allowed inside [os.*] overlays",
            ),
            other => ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                ctx.profile,
                unknown_key_msg(other, false, valid_keys),
            ),
        }
    }
    out
}

fn parse_mode_bindings(
    node: TomlNode<'_>,
    backtrace: &str,
    out: &mut RawModeLayer,
    ctx: &mut FieldParseCtx<'_>,
) {
    let Some(table) = node.as_table() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("table", node.toml_type()),
        );
        return;
    };
    if table.is_empty() {
        out.has_empty_binding_table = true;
        out.empty_binding_span = ctx.lines.span_for_range(table.span());
        backtrace.clone_into(&mut out.empty_binding_backtrace);
        return;
    }
    for (raw_key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, raw_key);
        if ctx.allow_empty_string_clear && val.as_str().is_some_and(str::is_empty) {
            out.clear_list.push(RawUnbindEntry {
                raw_notation: raw_key.to_owned(),
                span: ctx.lines.span_for_range(key_span),
                backtrace: bt,
            });
            continue;
        }
        let (commands, commands_description) =
            parse_shell_of_commands_with_description(val, &bt, ctx)
                .unwrap_or_else(|| (Shell::Empty, String::new()));
        out.bindings.push(RawBindingEntry {
            raw_notation: raw_key.to_owned(),
            commands,
            commands_description,
            span: ctx.lines.span_for_range(key_span),
            backtrace: bt,
        });
    }
}

fn parse_mode_unbind(
    node: TomlNode<'_>,
    backtrace: &str,
    out: &mut RawModeLayer,
    ctx: &mut FieldParseCtx<'_>,
) {
    if let Some(s) = node.as_str() {
        if s == "*" {
            out.clear_bindings = true;
        } else {
            ctx.sink.error(
                backtrace,
                ctx.lines.span_for_range(node.span()),
                ctx.profile,
                format!("Invalid unbind value '{s}'. Expected '*' or an array of key notations"),
            );
        }
        return;
    }
    let Some(arr) = node.as_array() else {
        ctx.sink.error(
            backtrace,
            ctx.lines.span_for_range(node.span()),
            ctx.profile,
            expected_type_msg("'*' or array of strings", node.toml_type()),
        );
        return;
    };
    for (idx, item) in arr.into_iter().enumerate() {
        let bt = join_index(backtrace, idx);
        if let Some(raw) = parse_string(item, &bt, ctx) {
            if raw == "*" {
                out.clear_bindings = true;
            } else {
                out.unbind_list.push(RawUnbindEntry {
                    raw_notation: raw.to_owned(),
                    span: ctx.lines.span_for_range(item.span()),
                    backtrace: bt,
                });
            }
        }
    }
}

/// Active state of a mode across sequential overlay layers before finalizing into [`ModeConfig`].
#[derive(Debug, Clone, Default)]
pub(super) struct ActiveModeState {
    /// Ordered surviving raw entries keyed by their currently resolved native key ID.
    pub(super) entries: BTreeMap<String, RawBindingEntry>,
}

/// Resolves the base `[mode]` layer under the base [`KeyMappingConfig`] for a specific profile.
pub(super) fn resolve_base_modes(
    base_layer: &RawModesLayer,
    key_mapping: &KeyMappingConfig,
    profile: TargetProfile,
    sink: &mut DiagnosticSink,
) -> BTreeMap<String, ActiveModeState> {
    let mut modes = BTreeMap::new();
    for (mode_name, raw_mode) in &base_layer.modes {
        let mut state = ActiveModeState::default();
        for entry in &raw_mode.bindings {
            match resolve_native_key_id(key_mapping, profile, &entry.raw_notation) {
                Ok(key_id) => {
                    if state.entries.contains_key(&key_id) {
                        sink.error(
                            &entry.backtrace,
                            entry.span,
                            Some(profile),
                            format!("'{key_id}' Binding redeclaration"),
                        );
                    }
                    state.entries.insert(key_id, entry.clone());
                }
                Err(msg) => {
                    sink.error(&entry.backtrace, entry.span, Some(profile), msg);
                }
            }
        }
        modes.insert(mode_name.clone(), state);
    }
    modes
}

/// Executes the exact 5-step sequential overlay merge (`TDD.md §4.3`) for one layer
/// (`is_overlay = true` for `[os.*]` overlays, `false` for `user_base` over embedded defaults).
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_overlay_modes_step(
    active_modes: &mut BTreeMap<String, ActiveModeState>,
    overlay_modes: Option<&RawModesLayer>,
    key_mapping: &mut KeyMappingConfig,
    key_mapping_patch: Option<&crate::parser::fields::KeyMappingPatch>,
    is_overlay: bool,
    profile: TargetProfile,
    emit_profile_warnings: bool,
    sink: &mut DiagnosticSink,
) {
    let (verbatim_matched, verbatim_notations, clear_verbatim_matched) = overlay_modes.map_or_else(
        || (BTreeMap::new(), BTreeMap::new(), BTreeMap::new()),
        |layer| {
            apply_steps_1_and_2(
                active_modes,
                layer,
                is_overlay,
                profile,
                emit_profile_warnings,
                sink,
            )
        },
    );

    // Step 3: Merge overlay [key-mapping] and re-resolve surviving inherited bindings.
    let keymap_changed = key_mapping_patch.is_some();
    if let Some(km_patch) = key_mapping_patch {
        km_patch.apply_into(key_mapping);
        reresolve_surviving_bindings(active_modes, key_mapping, profile, sink);
    }

    if let Some(layer) = overlay_modes {
        apply_steps_4_and_5(
            active_modes,
            layer,
            key_mapping,
            &verbatim_matched,
            &verbatim_notations,
            &clear_verbatim_matched,
            keymap_changed,
            profile,
            emit_profile_warnings,
            sink,
        );
    }
}

type VerbatimMatches = (
    BTreeMap<String, BTreeSet<usize>>,
    BTreeMap<String, BTreeSet<String>>,
    BTreeMap<String, BTreeSet<usize>>,
);

fn apply_steps_1_and_2(
    active_modes: &mut BTreeMap<String, ActiveModeState>,
    layer: &RawModesLayer,
    is_overlay: bool,
    profile: TargetProfile,
    emit_profile_warnings: bool,
    sink: &mut DiagnosticSink,
) -> VerbatimMatches {
    let mut verbatim_matched: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut verbatim_notations: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut clear_verbatim_matched: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();

    for (mode_name, ov_mode) in &layer.modes {
        let state = active_modes.entry(mode_name.clone()).or_default();
        if ov_mode.clear_bindings {
            state.entries.clear();
        }
        if is_overlay
            && emit_profile_warnings
            && ov_mode.has_empty_binding_table
            && !ov_mode.clear_bindings
            && ov_mode.unbind_list.is_empty()
            && ov_mode.clear_list.is_empty()
        {
            sink.warn(
                &ov_mode.empty_binding_backtrace,
                ov_mode.empty_binding_span,
                Some(profile),
                "empty 'binding = {}' in an [os.*] overlay does not clear inherited bindings; use `unbind = '*'` or `clear-bindings = true` instead",
            );
        }

        let mut matched_indices = BTreeSet::new();
        for (idx, unbind) in ov_mode.unbind_list.iter().enumerate() {
            let mut removed_any = false;
            state.entries.retain(|_, entry| {
                if entry.raw_notation == unbind.raw_notation {
                    removed_any = true;
                    false
                } else {
                    true
                }
            });
            if removed_any {
                matched_indices.insert(idx);
                verbatim_notations
                    .entry(mode_name.clone())
                    .or_default()
                    .insert(unbind.raw_notation.clone());
            }
        }
        // Verbatim pass for `key = ""` clears before any [key-mapping] change in this layer.
        let mut clear_matched_indices = BTreeSet::new();
        for (idx, clear) in ov_mode.clear_list.iter().enumerate() {
            let mut removed_any = false;
            state.entries.retain(|_, entry| {
                if entry.raw_notation == clear.raw_notation {
                    removed_any = true;
                    false
                } else {
                    true
                }
            });
            if removed_any {
                clear_matched_indices.insert(idx);
            }
        }
        verbatim_matched.insert(mode_name.clone(), matched_indices);
        clear_verbatim_matched.insert(mode_name.clone(), clear_matched_indices);
    }
    (verbatim_matched, verbatim_notations, clear_verbatim_matched)
}

fn reresolve_surviving_bindings(
    active_modes: &mut BTreeMap<String, ActiveModeState>,
    key_mapping: &KeyMappingConfig,
    profile: TargetProfile,
    sink: &mut DiagnosticSink,
) {
    for state in active_modes.values_mut() {
        let old_entries: Vec<RawBindingEntry> = state.entries.values().cloned().collect();
        state.entries.clear();
        for entry in old_entries {
            match resolve_native_key_id(key_mapping, profile, &entry.raw_notation) {
                Ok(key_id) => {
                    if state.entries.contains_key(&key_id) {
                        sink.error(
                            &entry.backtrace,
                            entry.span,
                            Some(profile),
                            format!(
                                "'{key_id}' Binding redeclaration after [key-mapping] override"
                            ),
                        );
                    }
                    state.entries.insert(key_id, entry);
                }
                Err(msg) => {
                    sink.error(&entry.backtrace, entry.span, Some(profile), msg);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_steps_4_and_5(
    active_modes: &mut BTreeMap<String, ActiveModeState>,
    layer: &RawModesLayer,
    key_mapping: &KeyMappingConfig,
    verbatim_matched: &BTreeMap<String, BTreeSet<usize>>,
    verbatim_notations: &BTreeMap<String, BTreeSet<String>>,
    clear_verbatim_matched: &BTreeMap<String, BTreeSet<usize>>,
    keymap_changed: bool,
    profile: TargetProfile,
    emit_profile_warnings: bool,
    sink: &mut DiagnosticSink,
) {
    for (mode_name, ov_mode) in &layer.modes {
        let state = active_modes.entry(mode_name.clone()).or_default();
        let already_matched = verbatim_matched.get(mode_name);
        let verbatim_set = verbatim_notations.get(mode_name);
        let clear_already_matched = clear_verbatim_matched.get(mode_name);
        let mut step4_unbound_ids: BTreeSet<String> = BTreeSet::new();

        // Only resolve Step-2 verbatim unbinds into key-ID collision checks when [key-mapping]
        // did NOT change in this layer (avoids false positives when switching `mod = 'super'`
        // after unbinding `cmd-h` and rebinding `mod-h`).
        if !keymap_changed && let Some(raw_set) = verbatim_set {
            for raw in raw_set {
                if let Ok(key_id) = resolve_native_key_id(key_mapping, profile, raw) {
                    step4_unbound_ids.insert(key_id);
                }
            }
        }

        for (idx, unbind) in ov_mode.unbind_list.iter().enumerate() {
            if already_matched.is_some_and(|set| set.contains(&idx)) {
                continue;
            }
            match resolve_native_key_id(key_mapping, profile, &unbind.raw_notation) {
                Ok(key_id) => {
                    step4_unbound_ids.insert(key_id.clone());
                    if state.entries.remove(&key_id).is_none() && emit_profile_warnings {
                        sink.warn(
                            &unbind.backtrace,
                            unbind.span,
                            Some(profile),
                            format!(
                                "unbind '{}' did not match any inherited binding in mode '{mode_name}'",
                                unbind.raw_notation
                            ),
                        );
                    }
                }
                Err(msg) => sink.error(&unbind.backtrace, unbind.span, Some(profile), msg),
            }
        }

        let mut seen_in_layer: BTreeSet<String> = BTreeSet::new();
        // Always resolve `key = ""` clears post-keymap so invalid keys error and same-layer
        // clear+bind collisions error even when `[key-mapping]` also changed in this layer.
        // Skip removing a second entry when Step 2 already matched this clear verbatim.
        for (idx, clear) in ov_mode.clear_list.iter().enumerate() {
            match resolve_native_key_id(key_mapping, profile, &clear.raw_notation) {
                Ok(key_id) => {
                    if !seen_in_layer.insert(key_id.clone()) {
                        sink.error(
                            &clear.backtrace,
                            clear.span,
                            Some(profile),
                            format!("'{key_id}' Binding redeclaration"),
                        );
                    }
                    if !clear_already_matched.is_some_and(|set| set.contains(&idx)) {
                        state.entries.remove(&key_id);
                    }
                }
                Err(msg) => sink.error(&clear.backtrace, clear.span, Some(profile), msg),
            }
        }

        for entry in &ov_mode.bindings {
            match resolve_native_key_id(key_mapping, profile, &entry.raw_notation) {
                Ok(key_id) => {
                    if !seen_in_layer.insert(key_id.clone()) {
                        sink.error(
                            &entry.backtrace,
                            entry.span,
                            Some(profile),
                            format!("'{key_id}' Binding redeclaration"),
                        );
                    }
                    let same_layer_redundant_unbind = step4_unbound_ids.contains(&key_id)
                        || verbatim_set.is_some_and(|set| set.contains(&entry.raw_notation));
                    if emit_profile_warnings && same_layer_redundant_unbind {
                        sink.warn(
                            &entry.backtrace,
                            entry.span,
                            Some(profile),
                            format!(
                                "binding '{}' unbinds and rebinds the same key in the same overlay layer; override it directly without unbind",
                                entry.raw_notation
                            ),
                        );
                    }
                    state.entries.insert(key_id, entry.clone());
                }
                Err(msg) => sink.error(&entry.backtrace, entry.span, Some(profile), msg),
            }
        }
    }
}

/// Compiles final surviving raw mode bindings into [`ModeConfig`] holding both logical & physical keys.
pub(super) fn finalize_modes(
    active_modes: &BTreeMap<String, ActiveModeState>,
    key_mapping: &KeyMappingConfig,
    profile: TargetProfile,
) -> BTreeMap<String, ModeConfig> {
    let mut out = BTreeMap::new();
    for (mode_name, state) in active_modes {
        let mut bindings = BTreeMap::new();
        for (key_id, entry) in &state.entries {
            if let Ok((modifiers, logical_key, ansi_physical_key)) =
                key_mapping.resolve_binding_key(&entry.raw_notation)
            {
                let effective_id = compute_native_key_id(
                    key_mapping,
                    profile,
                    modifiers,
                    logical_key,
                    ansi_physical_key,
                );
                let _ = key_id;
                bindings.insert(
                    effective_id.clone(),
                    CompiledBinding {
                        modifiers,
                        logical_key,
                        ansi_physical_key,
                        description_with_key_code: effective_id,
                        description_with_key_notation: entry.raw_notation.clone(),
                        commands_description: entry.commands_description.clone(),
                        commands: entry.commands.clone(),
                    },
                );
            }
        }
        out.insert(mode_name.clone(), ModeConfig { bindings });
    }
    out
}

fn resolve_native_key_id(
    key_mapping: &KeyMappingConfig,
    profile: TargetProfile,
    raw_notation: &str,
) -> Result<String, String> {
    let (modifiers, logical_key, ansi_physical_key) =
        key_mapping.resolve_binding_key(raw_notation)?;
    Ok(compute_native_key_id(
        key_mapping,
        profile,
        modifiers,
        logical_key,
        ansi_physical_key,
    ))
}

fn compute_native_key_id(
    key_mapping: &KeyMappingConfig,
    profile: TargetProfile,
    modifiers: crate::keymap::Modifiers,
    logical_key: Option<crate::keymap::KeyCode>,
    ansi_physical_key: crate::keymap::KeyCode,
) -> String {
    let use_logical = profile.is_linux() && !key_mapping.use_physical_preset;
    let effective_key = if use_logical {
        logical_key.unwrap_or(ansi_physical_key)
    } else {
        ansi_physical_key
    };
    format_canonical_key_id(modifiers, effective_key)
}
