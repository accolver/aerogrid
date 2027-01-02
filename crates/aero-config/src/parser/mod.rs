//! Upstream and extension TOML parser and 5-profile `[os.*]` synthesizer (TDD.md §4).

mod fields;
mod modes;
mod toml_util;

use std::collections::{BTreeMap, BTreeSet};

use aero_cli_args::{CmdArgs, LogicalWorkspaceName, MonitorDescription, Shell, WorkspaceTarget};
use aero_platform::BackendCapabilities;
use toml_edit::ImDocument;

use crate::keymap::{KeyMappingConfig, export_profile_keymap};
use crate::parser::fields::{
    ExecPatch, FieldParseCtx, GapsPatch, KeyMappingPatch, parse_app_launch, parse_bool,
    parse_deprecated_after_login_command, parse_deprecated_indent, parse_deprecated_startup_layout,
    parse_exec, parse_focus_follows_mouse, parse_gaps, parse_i32, parse_ipc, parse_key_mapping,
    parse_layout, parse_on_window_detected_array, parse_orientation, parse_persistent_workspaces,
    parse_shell_of_commands, parse_string_array, parse_windows_extension_key,
    parse_workspace_labels, parse_workspace_to_monitor_assignment,
};
use crate::parser::modes::{
    RawModesLayer, apply_overlay_modes_step, finalize_modes, parse_modes_layer, resolve_base_modes,
};
use crate::parser::toml_util::{
    DiagnosticSink, LineIndex, TomlNode, TomlTableRef, expected_type_msg, join_path,
    unknown_key_msg,
};
use crate::schema::{
    AppLaunchRule, ConfigVersion, DefaultAccordionOrientationConfig, DefaultRootLayoutConfig,
    DefaultRootOrientationConfig, ExecConfig, FocusFollowsMouseConfig, IpcConfig, KdeConfig,
    LinuxConfig, NewWindowPlacementConfig, ParseConfigResult, ParseOptions, SourceSpan,
    SynthesizedConfig, TargetProfile, WindowDetectedCallback, WindowDetectedMatcher,
    WindowLaunchRule, WindowsConfig,
};

const ROOT_KEYS: &[&str] = &[
    "config-version",
    "after-login-command",
    "after-startup-command",
    "on-focus-changed",
    "on-focused-monitor-changed",
    "on-mode-changed",
    "exec-on-workspace-change",
    "enable-normalization-flatten-containers",
    "enable-normalization-opposite-orientation-for-nested-containers",
    "default-root-container-layout",
    "default-root-container-orientation",
    "default-accordion-orientation",
    "new-window-placement",
    "accordion-padding",
    "start-at-login",
    "auto-reload-config",
    "automatically-unhide-macos-hidden-apps",
    "experimental-native-tabs",
    "persistent-workspaces",
    "workspace-labels",
    "workspace-default-monitor",
    "app-launch",
    "window-launch",
    "workspace-to-monitor-force-assignment",
    "gaps",
    "focus-follows-mouse",
    "exec",
    "key-mapping",
    "mode",
    "on-window-detected",
    "non-empty-workspaces-root-containers-layout-on-startup",
    "indent-for-nested-containers-with-the-same-orientation",
    "ipc",
    "os",
];

const OVERLAY_COMMON_KEYS: &[&str] = &[
    "after-login-command",
    "after-startup-command",
    "on-focus-changed",
    "on-focused-monitor-changed",
    "on-mode-changed",
    "exec-on-workspace-change",
    "enable-normalization-flatten-containers",
    "enable-normalization-opposite-orientation-for-nested-containers",
    "default-root-container-layout",
    "default-root-container-orientation",
    "default-accordion-orientation",
    "new-window-placement",
    "accordion-padding",
    "start-at-login",
    "auto-reload-config",
    "automatically-unhide-macos-hidden-apps",
    "experimental-native-tabs",
    "persistent-workspaces",
    "workspace-labels",
    "workspace-default-monitor",
    "app-launch",
    "window-launch",
    "workspace-to-monitor-force-assignment",
    "gaps",
    "focus-follows-mouse",
    "exec",
    "key-mapping",
    "mode",
    "on-window-detected",
    "non-empty-workspaces-root-containers-layout-on-startup",
    "indent-for-nested-containers-with-the-same-orientation",
    "ipc",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerKind {
    Base,
    MacOs,
    Linux,
    LinuxX11,
    LinuxWayland,
    LinuxGnome,
    LinuxKde,
    Windows,
}

impl LayerKind {
    const fn is_overlay(self) -> bool {
        !matches!(self, Self::Base)
    }

    const fn allow_linux_physical_preset(self) -> bool {
        matches!(
            self,
            Self::Linux | Self::LinuxX11 | Self::LinuxWayland | Self::LinuxGnome | Self::LinuxKde
        )
    }
}

/// Parsed patch representing either the base root table or one `[os.*]` overlay table.
#[derive(Debug, Clone, Default)]
struct RawLayerPatch {
    has_direct_keys: bool,
    after_startup_command: Option<Shell<CmdArgs>>,
    on_focus_changed: Option<Shell<CmdArgs>>,
    on_focused_monitor_changed: Option<Shell<CmdArgs>>,
    on_mode_changed: Option<Shell<CmdArgs>>,
    exec_on_workspace_change: Option<Vec<String>>,
    enable_normalization_flatten_containers: Option<bool>,
    enable_normalization_opposite_orientation_for_nested_containers: Option<bool>,
    default_root_container_layout: Option<DefaultRootLayoutConfig>,
    default_root_container_orientation: Option<DefaultRootOrientationConfig>,
    default_accordion_orientation: Option<DefaultAccordionOrientationConfig>,
    new_window_placement: Option<NewWindowPlacementConfig>,
    accordion_padding: Option<i32>,
    start_at_login: Option<bool>,
    auto_reload_config: Option<bool>,
    automatically_unhide_macos_hidden_apps: Option<bool>,
    experimental_native_tabs: Option<bool>,
    persistent_workspaces: Option<(Vec<LogicalWorkspaceName>, String, Option<SourceSpan>)>,
    persistent_workspaces_declared: Option<(String, Option<SourceSpan>)>,
    workspace_labels: BTreeMap<String, String>,
    workspace_default_monitor: BTreeMap<LogicalWorkspaceName, String>,
    app_launch: BTreeMap<String, AppLaunchRule>,
    window_launch: BTreeMap<String, BTreeMap<String, WindowLaunchRule>>,
    workspace_to_monitor_force_assignment:
        Option<BTreeMap<LogicalWorkspaceName, Vec<MonitorDescription>>>,
    gaps: Option<GapsPatch>,
    focus_follows_mouse: Option<FocusFollowsMouseConfig>,
    exec: Option<ExecPatch>,
    key_mapping: Option<KeyMappingPatch>,
    modes: Option<RawModesLayer>,
    on_window_detected: Option<Vec<WindowDetectedCallback>>,
    ipc: Option<IpcConfig>,
    kde_modal_overlay: Option<bool>,
    windows_override: Option<WindowsConfig>,
}

impl RawLayerPatch {
    /// Strips spans and user-only declaration trackers from embedded `DEFAULT_CONFIG_TOML` layers
    /// so default-config line numbers and `persistent-workspaces` declarations never leak into
    /// user config diagnostics (`TDD.md §4.1`).
    fn sanitize_for_default_layer(&mut self) {
        if let Some((_, _, ref mut span)) = self.persistent_workspaces {
            *span = None;
        }
        self.persistent_workspaces_declared = None;
        if let Some(ref mut modes) = self.modes {
            modes.strip_spans();
        }
    }
}

/// Parsed `[os.*]` overlay tree.
#[derive(Debug, Clone, Default)]
struct ParsedOverlays {
    macos: Option<RawLayerPatch>,
    linux: Option<RawLayerPatch>,
    linux_x11: Option<RawLayerPatch>,
    linux_wayland: Option<RawLayerPatch>,
    linux_gnome: Option<RawLayerPatch>,
    linux_kde: Option<RawLayerPatch>,
    windows: Option<RawLayerPatch>,
}

impl ParsedOverlays {
    fn sanitize_for_default_layer(&mut self) {
        for layer in [
            &mut self.macos,
            &mut self.linux,
            &mut self.linux_x11,
            &mut self.linux_wayland,
            &mut self.linux_gnome,
            &mut self.linux_kde,
            &mut self.windows,
        ]
        .into_iter()
        .flatten()
        {
            layer.sanitize_for_default_layer();
        }
    }

    fn has_explicit_overlay_for(&self, profile: TargetProfile) -> bool {
        let has_direct =
            |opt: &Option<RawLayerPatch>| opt.as_ref().is_some_and(|p| p.has_direct_keys);
        match profile {
            TargetProfile::MacOs => has_direct(&self.macos),
            TargetProfile::LinuxX11 => has_direct(&self.linux_x11),
            TargetProfile::LinuxGnome => {
                has_direct(&self.linux_wayland) || has_direct(&self.linux_gnome)
            }
            TargetProfile::LinuxKde => {
                has_direct(&self.linux_wayland) || has_direct(&self.linux_kde)
            }
            TargetProfile::Windows => has_direct(&self.windows),
        }
    }

    fn layers_for(&self, profile: TargetProfile) -> Vec<&RawLayerPatch> {
        let mut out = Vec::with_capacity(3);
        match profile {
            TargetProfile::MacOs => {
                if let Some(ref p) = self.macos {
                    out.push(p);
                }
            }
            TargetProfile::LinuxX11 => {
                if let Some(ref p) = self.linux {
                    out.push(p);
                }
                if let Some(ref p) = self.linux_x11 {
                    out.push(p);
                }
            }
            TargetProfile::LinuxGnome => {
                if let Some(ref p) = self.linux {
                    out.push(p);
                }
                if let Some(ref p) = self.linux_wayland {
                    out.push(p);
                }
                if let Some(ref p) = self.linux_gnome {
                    out.push(p);
                }
            }
            TargetProfile::LinuxKde => {
                if let Some(ref p) = self.linux {
                    out.push(p);
                }
                if let Some(ref p) = self.linux_wayland {
                    out.push(p);
                }
                if let Some(ref p) = self.linux_kde {
                    out.push(p);
                }
            }
            TargetProfile::Windows => {
                if let Some(ref p) = self.windows {
                    out.push(p);
                }
            }
        }
        out
    }
}

/// Parses raw TOML configuration text against all 5 synthesized target profiles (`TDD.md §4`).
#[must_use]
pub fn parse_config_str(raw_toml: &str, opts: &ParseOptions) -> ParseConfigResult {
    let lines = LineIndex::new(raw_toml);
    let mut sink = DiagnosticSink::default();

    let doc = match ImDocument::parse(raw_toml) {
        Ok(d) => d,
        Err(err) => {
            sink.fatal_error(
                "",
                lines.span_for_range(err.span()),
                format!("TOML syntax error: {}", err.message()),
            );
            let mut profiles = BTreeMap::new();
            for p in TargetProfile::ALL {
                profiles.insert(p, SynthesizedConfig::default());
            }
            return ParseConfigResult {
                active_profile: opts.active_profile,
                profiles,
                errors: sink.errors,
                warnings: sink.warnings,
            };
        }
    };

    let root = TomlTableRef::Table(doc.as_table());
    let config_version = parse_root_config_version(root, opts.merge_defaults, &lines, &mut sink);

    let mut overlays = ParsedOverlays::default();
    let base_patch = parse_layer_table(
        root,
        "",
        LayerKind::Base,
        None,
        &lines,
        opts,
        &mut sink,
        Some(&mut overlays),
    );

    let default_layers = opts.merge_defaults.then(|| parse_default_layers(opts));

    if config_version == ConfigVersion::V1 {
        sink.warn(
            "",
            None,
            None,
            "The current 'config-version = 1' is outdated. Please consider migrating to 'config-version = 2'. See https://nikitabobko.github.io/AeroSpace/guide#config-version for the migration guide.",
        );
    }

    let mut profiles = BTreeMap::new();
    for profile in TargetProfile::ALL {
        let emit_profile_warnings =
            profile == opts.active_profile || overlays.has_explicit_overlay_for(profile);
        let cfg = synthesize_profile(
            profile,
            config_version,
            default_layers.as_ref(),
            &base_patch,
            &overlays.layers_for(profile),
            opts,
            emit_profile_warnings,
            &mut sink,
        );
        profiles.insert(profile, cfg);
    }

    sink.collapse_universal_profile_diagnostics();

    ParseConfigResult {
        active_profile: opts.active_profile,
        profiles,
        errors: sink.errors,
        warnings: sink.warnings,
    }
}

/// Parses the embedded upstream-compatible `default-config.toml` (`v2`).
#[must_use]
pub fn default_config(opts: &ParseOptions) -> ParseConfigResult {
    let opts = ParseOptions {
        merge_defaults: false,
        ..opts.clone()
    };
    parse_config_str(crate::DEFAULT_CONFIG_TOML, &opts)
}

fn parse_default_layers(opts: &ParseOptions) -> (RawLayerPatch, ParsedOverlays) {
    let default_opts = ParseOptions {
        merge_defaults: false,
        ..opts.clone()
    };
    let lines = LineIndex::new(crate::DEFAULT_CONFIG_TOML);
    let mut sink = DiagnosticSink::default();
    let mut overlays = ParsedOverlays::default();
    let mut base = if let Ok(doc) = ImDocument::parse(crate::DEFAULT_CONFIG_TOML) {
        let root = TomlTableRef::Table(doc.as_table());
        parse_layer_table(
            root,
            "",
            LayerKind::Base,
            None,
            &lines,
            &default_opts,
            &mut sink,
            Some(&mut overlays),
        )
    } else {
        RawLayerPatch::default()
    };
    base.sanitize_for_default_layer();
    overlays.sanitize_for_default_layer();
    (base, overlays)
}

fn parse_root_config_version(
    root: TomlTableRef<'_>,
    merge_defaults: bool,
    lines: &LineIndex<'_>,
    sink: &mut DiagnosticSink,
) -> ConfigVersion {
    let Some((_span, node)) = root.get("config-version") else {
        return if merge_defaults {
            ConfigVersion::V2
        } else {
            ConfigVersion::V1
        };
    };
    let Some(raw) = node.as_i64() else {
        sink.error(
            "config-version",
            lines.span_for_range(node.span()),
            None,
            expected_type_msg("integer", node.toml_type()),
        );
        return ConfigVersion::V1;
    };
    match raw {
        1 => ConfigVersion::V1,
        2 => ConfigVersion::V2,
        _ => {
            sink.error(
                "config-version",
                lines.span_for_range(node.span()),
                None,
                "config-version must be in [1, 2] range",
            );
            ConfigVersion::V1
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_layer_table(
    table: TomlTableRef<'_>,
    prefix: &str,
    kind: LayerKind,
    profile_hint: Option<TargetProfile>,
    lines: &LineIndex<'_>,
    opts: &ParseOptions,
    sink: &mut DiagnosticSink,
    mut overlays_out: Option<&mut ParsedOverlays>,
) -> RawLayerPatch {
    let mut patch = RawLayerPatch::default();
    let mut windows_cfg = WindowsConfig::default();
    let mut has_windows_ext = false;

    for (key, key_span, val) in table.entries() {
        let bt = join_path(prefix, key);
        if key == "config-version" {
            if kind.is_overlay() {
                sink.error(
                    &bt,
                    lines.span_for_range(key_span),
                    profile_hint,
                    "config-version is file-global and cannot be overridden inside [os.*] overlays",
                );
            }
            continue;
        }
        if key == "os" && !kind.is_overlay() {
            if let Some(ref mut ov) = overlays_out {
                parse_os_root_table(val, &bt, lines, opts, sink, ov);
            }
            continue;
        }
        if kind == LayerKind::Linux && matches!(key, "x11" | "wayland" | "gnome" | "kde") {
            if let Some(ref mut ov) = overlays_out {
                parse_linux_sub_overlay(key, val, &bt, lines, opts, sink, ov);
            }
            continue;
        }

        let mut ctx = FieldParseCtx {
            lines,
            sink,
            profile: profile_hint,
            inherited_env: &opts.inherited_env,
            allow_empty_string_clear: opts.merge_defaults,
        };
        patch.has_direct_keys = true;
        if kind == LayerKind::LinuxKde && key == "modal-overlay" {
            patch.kde_modal_overlay = parse_bool(val, &bt, &mut ctx);
            continue;
        }
        if kind == LayerKind::Windows
            && parse_windows_extension_key(key, val, &bt, &mut windows_cfg, &mut ctx)
        {
            has_windows_ext = true;
            continue;
        }

        if !parse_common_field(key, key_span.clone(), val, &bt, kind, &mut patch, &mut ctx) {
            let valid = valid_keys_for_layer(kind);
            ctx.sink.error(
                &bt,
                ctx.lines.span_for_range(key_span),
                profile_hint,
                unknown_key_msg(key, !kind.is_overlay(), &valid),
            );
        }
    }

    if has_windows_ext {
        patch.windows_override = Some(windows_cfg);
    }
    patch
}

fn parse_common_field(
    key: &str,
    key_span: Option<std::ops::Range<usize>>,
    val: TomlNode<'_>,
    bt: &str,
    kind: LayerKind,
    patch: &mut RawLayerPatch,
    ctx: &mut FieldParseCtx<'_>,
) -> bool {
    match key {
        "after-login-command" => parse_deprecated_after_login_command(val, bt, ctx),
        "after-startup-command" => {
            if let Some(shell) = parse_shell_of_commands(val, bt, ctx) {
                patch.after_startup_command = Some(shell);
            }
        }
        "on-focus-changed" => {
            if let Some(shell) = parse_shell_of_commands(val, bt, ctx) {
                patch.on_focus_changed = Some(shell);
            }
        }
        "on-focused-monitor-changed" => {
            if let Some(shell) = parse_shell_of_commands(val, bt, ctx) {
                patch.on_focused_monitor_changed = Some(shell);
            }
        }
        "on-mode-changed" => {
            if let Some(shell) = parse_shell_of_commands(val, bt, ctx) {
                patch.on_mode_changed = Some(shell);
            }
        }
        "exec-on-workspace-change" => {
            patch.exec_on_workspace_change = parse_string_array(val, bt, ctx);
        }
        "enable-normalization-flatten-containers" => {
            patch.enable_normalization_flatten_containers = parse_bool(val, bt, ctx);
        }
        "enable-normalization-opposite-orientation-for-nested-containers" => {
            patch.enable_normalization_opposite_orientation_for_nested_containers =
                parse_bool(val, bt, ctx);
        }
        "default-root-container-layout" => {
            patch.default_root_container_layout = parse_layout(val, bt, ctx);
        }
        "default-root-container-orientation" => {
            patch.default_root_container_orientation = parse_orientation(val, bt, ctx);
        }
        "default-accordion-orientation" => {
            patch.default_accordion_orientation = fields::parse_accordion_orientation(val, bt, ctx);
        }
        "new-window-placement" => {
            patch.new_window_placement = fields::parse_new_window_placement(val, bt, ctx);
        }
        "accordion-padding" => patch.accordion_padding = parse_i32(val, bt, ctx),
        "start-at-login" => patch.start_at_login = parse_bool(val, bt, ctx),
        "auto-reload-config" => patch.auto_reload_config = parse_bool(val, bt, ctx),
        "automatically-unhide-macos-hidden-apps" => {
            patch.automatically_unhide_macos_hidden_apps = parse_bool(val, bt, ctx);
        }
        "experimental-native-tabs" => patch.experimental_native_tabs = parse_bool(val, bt, ctx),
        "persistent-workspaces" => {
            let span = ctx.lines.span_for_range(key_span);
            patch.persistent_workspaces_declared = Some((bt.to_owned(), span));
            if let Some(list) = parse_persistent_workspaces(val, bt, ctx) {
                patch.persistent_workspaces = Some((list, bt.to_owned(), span));
            }
        }
        "workspace-labels" => patch.workspace_labels = parse_workspace_labels(val, bt, ctx),
        "workspace-default-monitor" => {
            patch.workspace_default_monitor = fields::parse_workspace_defaults(val, bt, ctx);
        }
        "app-launch" => patch.app_launch = parse_app_launch(val, bt, ctx),
        "window-launch" => patch.window_launch = fields::parse_window_launch(val, bt, ctx),
        "workspace-to-monitor-force-assignment" => {
            patch.workspace_to_monitor_force_assignment =
                parse_workspace_to_monitor_assignment(val, bt, ctx);
        }
        "gaps" => {
            let mut g = patch.gaps.clone().unwrap_or_default();
            parse_gaps(val, bt, &mut g, ctx);
            patch.gaps = Some(g);
        }
        "focus-follows-mouse" => {
            patch.focus_follows_mouse = parse_focus_follows_mouse(val, bt, ctx);
        }
        "exec" => patch.exec = parse_exec(val, bt, ctx),
        "key-mapping" => {
            patch.key_mapping = Some(parse_key_mapping(
                val,
                bt,
                kind.allow_linux_physical_preset(),
                ctx,
            ));
        }
        "mode" => patch.modes = Some(parse_modes_layer(val, bt, kind.is_overlay(), ctx)),
        "on-window-detected" => {
            patch.on_window_detected = Some(parse_on_window_detected_array(val, bt, ctx));
        }
        "non-empty-workspaces-root-containers-layout-on-startup" => {
            parse_deprecated_startup_layout(val, bt, ctx);
        }
        "indent-for-nested-containers-with-the-same-orientation" => {
            parse_deprecated_indent(val, bt, ctx);
        }
        "ipc" => patch.ipc = parse_ipc(val, bt, ctx),
        _ => return false,
    }
    true
}

fn valid_keys_for_layer(kind: LayerKind) -> Vec<&'static str> {
    if !kind.is_overlay() {
        return ROOT_KEYS.to_vec();
    }
    let mut keys = OVERLAY_COMMON_KEYS.to_vec();
    match kind {
        LayerKind::Linux => keys.extend_from_slice(&["x11", "wayland", "gnome", "kde"]),
        LayerKind::LinuxKde => keys.push("modal-overlay"),
        LayerKind::Windows => {
            keys.extend_from_slice(&["hide-strategy", "hotkey-backend", "mask-key-vk"]);
        }
        _ => {}
    }
    keys
}

fn parse_os_root_table(
    node: TomlNode<'_>,
    backtrace: &str,
    lines: &LineIndex<'_>,
    opts: &ParseOptions,
    sink: &mut DiagnosticSink,
    overlays: &mut ParsedOverlays,
) {
    let Some(table) = node.as_table() else {
        sink.error(
            backtrace,
            lines.span_for_range(node.span()),
            None,
            expected_type_msg("table", node.toml_type()),
        );
        return;
    };
    for (key, key_span, val) in table.entries() {
        let bt = join_path(backtrace, key);
        match key {
            "macos" => {
                if let Some(t) =
                    require_table_for_overlay(val, &bt, Some(TargetProfile::MacOs), lines, sink)
                {
                    overlays.macos = Some(parse_layer_table(
                        t,
                        &bt,
                        LayerKind::MacOs,
                        Some(TargetProfile::MacOs),
                        lines,
                        opts,
                        sink,
                        None,
                    ));
                }
            }
            "linux" => {
                if let Some(t) = require_table_for_overlay(val, &bt, None, lines, sink) {
                    overlays.linux = Some(parse_layer_table(
                        t,
                        &bt,
                        LayerKind::Linux,
                        None,
                        lines,
                        opts,
                        sink,
                        Some(overlays),
                    ));
                }
            }
            "windows" => {
                if let Some(t) =
                    require_table_for_overlay(val, &bt, Some(TargetProfile::Windows), lines, sink)
                {
                    overlays.windows = Some(parse_layer_table(
                        t,
                        &bt,
                        LayerKind::Windows,
                        Some(TargetProfile::Windows),
                        lines,
                        opts,
                        sink,
                        None,
                    ));
                }
            }
            other => sink.error(
                &bt,
                lines.span_for_range(key_span),
                None,
                unknown_key_msg(other, false, &["macos", "linux", "windows"]),
            ),
        }
    }
}

fn parse_linux_sub_overlay(
    key: &str,
    val: TomlNode<'_>,
    bt: &str,
    lines: &LineIndex<'_>,
    opts: &ParseOptions,
    sink: &mut DiagnosticSink,
    overlays: &mut ParsedOverlays,
) {
    let (kind, profile_hint) = match key {
        "x11" => (LayerKind::LinuxX11, Some(TargetProfile::LinuxX11)),
        "wayland" => (LayerKind::LinuxWayland, None),
        "gnome" => (LayerKind::LinuxGnome, Some(TargetProfile::LinuxGnome)),
        "kde" => (LayerKind::LinuxKde, Some(TargetProfile::LinuxKde)),
        _ => return,
    };
    let Some(t) = require_table_for_overlay(val, bt, profile_hint, lines, sink) else {
        return;
    };
    let parsed = parse_layer_table(t, bt, kind, profile_hint, lines, opts, sink, None);
    match key {
        "x11" => overlays.linux_x11 = Some(parsed),
        "wayland" => overlays.linux_wayland = Some(parsed),
        "gnome" => overlays.linux_gnome = Some(parsed),
        "kde" => overlays.linux_kde = Some(parsed),
        _ => {}
    }
}

fn require_table_for_overlay<'a>(
    node: TomlNode<'a>,
    backtrace: &str,
    profile: Option<TargetProfile>,
    lines: &LineIndex<'_>,
    sink: &mut DiagnosticSink,
) -> Option<TomlTableRef<'a>> {
    if let Some(t) = node.as_table() {
        Some(t)
    } else {
        sink.error(
            backtrace,
            lines.span_for_range(node.span()),
            profile,
            expected_type_msg("table", node.toml_type()),
        );
        None
    }
}

#[derive(Default)]
struct ProfileBuildTracker {
    exec_inherit: Option<bool>,
    exec_env_vars: Option<BTreeMap<String, String>>,
    exec_shell: Option<Vec<String>>,
    modes_declared_at: Option<(String, Option<SourceSpan>)>,
    persistent_ws_declared: Option<(String, Option<SourceSpan>)>,
    has_key_notation_entries: bool,
}

impl ProfileBuildTracker {
    fn apply_layer(
        &mut self,
        layer: &RawLayerPatch,
        profile: TargetProfile,
        cfg: &mut SynthesizedConfig,
    ) {
        apply_scalar_and_table_fields(layer, profile, cfg);
        if let Some(ref ex) = layer.exec {
            if let Some(b) = ex.inherit_env_vars {
                self.exec_inherit = Some(b);
            }
            if let Some(ref map) = ex.env_vars {
                let target_map = self.exec_env_vars.get_or_insert_with(BTreeMap::new);
                for (k, v) in map {
                    target_map.insert(k.clone(), v.clone());
                }
            }
            if let Some(ref sh) = ex.shell {
                self.exec_shell = Some(sh.clone());
            }
        }
        if let Some(ref d) = layer.persistent_workspaces_declared {
            self.persistent_ws_declared = Some(d.clone());
        }
        if let Some(ref m) = layer.modes
            && m.modes_declared
        {
            self.modes_declared_at = Some((m.modes_backtrace.clone(), m.modes_span));
        }
        if let Some(ref km) = layer.key_mapping {
            self.has_key_notation_entries |= km.has_key_notation_entries;
        }
    }
}

/// Layers optional embedded defaults + user `base` onto `cfg`, `tracker`, and `key_mapping`,
/// returning the initial active mode table before user `[os.*]` overlays.
#[allow(clippy::too_many_arguments)]
fn apply_default_and_base_layers(
    profile: TargetProfile,
    default_layers: Option<&(RawLayerPatch, ParsedOverlays)>,
    base: &RawLayerPatch,
    cfg: &mut SynthesizedConfig,
    tracker: &mut ProfileBuildTracker,
    key_mapping: &mut KeyMappingConfig,
    emit_profile_warnings: bool,
    sink: &mut DiagnosticSink,
) -> BTreeMap<String, crate::parser::modes::ActiveModeState> {
    let Some((default_base, default_overlays)) = default_layers else {
        tracker.apply_layer(base, profile, cfg);
        if let Some(ref km) = base.key_mapping {
            km.apply_into(key_mapping);
        }
        return base.modes.as_ref().map_or_else(BTreeMap::new, |m| {
            resolve_base_modes(m, key_mapping, profile, sink)
        });
    };

    tracker.apply_layer(default_base, profile, cfg);
    if let Some(ref km) = default_base.key_mapping {
        km.apply_into(key_mapping);
    }
    let mut modes = default_base.modes.as_ref().map_or_else(BTreeMap::new, |m| {
        resolve_base_modes(m, key_mapping, profile, sink)
    });
    for default_overlay in default_overlays.layers_for(profile) {
        tracker.apply_layer(default_overlay, profile, cfg);
        apply_overlay_modes_step(
            &mut modes,
            default_overlay.modes.as_ref(),
            key_mapping,
            default_overlay.key_mapping.as_ref(),
            true,
            profile,
            false,
            sink,
        );
    }
    // Reset user-only declaration trackers after default layers.
    tracker.modes_declared_at = None;
    tracker.persistent_ws_declared = None;
    tracker.has_key_notation_entries = false;

    tracker.apply_layer(base, profile, cfg);
    apply_overlay_modes_step(
        &mut modes,
        base.modes.as_ref(),
        key_mapping,
        base.key_mapping.as_ref(),
        false,
        profile,
        emit_profile_warnings,
        sink,
    );
    modes
}

/// Synthesizes one [`TargetProfile`] by sequentially layering
/// `(optional default_base -> default_overlays) -> user_base -> user_overlays...` and running
/// all post-overlay validations and cross-field checks.
#[allow(clippy::too_many_arguments)]
fn synthesize_profile(
    profile: TargetProfile,
    version: ConfigVersion,
    default_layers: Option<&(RawLayerPatch, ParsedOverlays)>,
    base: &RawLayerPatch,
    overlays: &[&RawLayerPatch],
    opts: &ParseOptions,
    emit_profile_warnings: bool,
    sink: &mut DiagnosticSink,
) -> SynthesizedConfig {
    let mut cfg = SynthesizedConfig {
        version,
        ..SynthesizedConfig::default()
    };
    let mut tracker = ProfileBuildTracker::default();
    let mut key_mapping = KeyMappingConfig::default();

    let mut active_modes = apply_default_and_base_layers(
        profile,
        default_layers,
        base,
        &mut cfg,
        &mut tracker,
        &mut key_mapping,
        emit_profile_warnings,
        sink,
    );

    for overlay in overlays {
        tracker.apply_layer(overlay, profile, &mut cfg);
        apply_overlay_modes_step(
            &mut active_modes,
            overlay.modes.as_ref(),
            &mut key_mapping,
            overlay.key_mapping.as_ref(),
            true,
            profile,
            emit_profile_warnings,
            sink,
        );
    }

    cfg.key_mapping = key_mapping.clone();
    cfg.linux.use_physical_preset = key_mapping.use_physical_preset;
    cfg.modes = finalize_modes(&active_modes, &key_mapping, profile);
    cfg.exec = finalize_exec(
        profile,
        &tracker,
        &opts.inherited_env,
        emit_profile_warnings,
        sink,
    );

    if version == ConfigVersion::V1 {
        if let Some((bt, span)) = tracker.persistent_ws_declared {
            sink.error(
                bt,
                span,
                Some(profile),
                "This config option is only available since 'config-version = 2'",
            );
        }
        cfg.persistent_workspaces = derive_v1_persistent_workspaces(&cfg);
    }

    if let Some((bt, span)) = tracker.modes_declared_at
        && !cfg.modes.contains_key("main")
    {
        sink.error(bt, span, Some(profile), "Please specify 'main' mode");
    }

    run_post_overlay_checks(
        profile,
        &mut cfg,
        opts,
        tracker.has_key_notation_entries,
        emit_profile_warnings,
        sink,
    );

    let restrict_repeat = matches!(profile, TargetProfile::MacOs | TargetProfile::LinuxKde);
    cfg.keymaps = cfg
        .modes
        .iter()
        .map(|(name, mode)| export_profile_keymap(name, mode, restrict_repeat))
        .collect();

    cfg
}

fn apply_scalar_and_table_fields(
    layer: &RawLayerPatch,
    profile: TargetProfile,
    cfg: &mut SynthesizedConfig,
) {
    if let Some(ref s) = layer.after_startup_command {
        cfg.after_startup_command = s.clone();
    }
    if let Some(ref s) = layer.on_focus_changed {
        cfg.on_focus_changed = s.clone();
    }
    if let Some(ref s) = layer.on_focused_monitor_changed {
        cfg.on_focused_monitor_changed = s.clone();
    }
    if let Some(ref s) = layer.on_mode_changed {
        cfg.on_mode_changed = s.clone();
    }
    if let Some(ref v) = layer.exec_on_workspace_change {
        cfg.exec_on_workspace_change.clone_from(v);
    }
    if let Some(b) = layer.enable_normalization_flatten_containers {
        cfg.enable_normalization_flatten_containers = b;
    }
    if let Some(b) = layer.enable_normalization_opposite_orientation_for_nested_containers {
        cfg.enable_normalization_opposite_orientation_for_nested_containers = b;
    }
    if let Some(v) = layer.default_root_container_layout {
        cfg.default_root_container_layout = v;
    }
    if let Some(v) = layer.default_root_container_orientation {
        cfg.default_root_container_orientation = v;
    }
    if let Some(v) = layer.default_accordion_orientation {
        cfg.default_accordion_orientation = v;
    }
    if let Some(v) = layer.new_window_placement {
        cfg.new_window_placement = v;
    }
    if let Some(v) = layer.accordion_padding {
        cfg.accordion_padding = v;
    }
    if let Some(b) = layer.start_at_login {
        cfg.start_at_login = b;
    }
    if let Some(b) = layer.auto_reload_config {
        cfg.auto_reload_config = b;
    }
    if let Some(b) = layer.automatically_unhide_macos_hidden_apps {
        cfg.automatically_unhide_macos_hidden_apps = b;
    }
    if let Some(b) = layer.experimental_native_tabs {
        cfg.experimental_native_tabs = b;
    }
    if let Some((ref list, _, _)) = layer.persistent_workspaces {
        cfg.persistent_workspaces.clone_from(list);
    }
    cfg.workspace_labels.extend(layer.workspace_labels.clone());
    cfg.workspace_default_monitor
        .extend(layer.workspace_default_monitor.clone());
    cfg.app_launch.extend(layer.app_launch.clone());
    for (app_id, titles) in &layer.window_launch {
        cfg.window_launch
            .entry(app_id.clone())
            .or_default()
            .extend(titles.clone());
    }
    if let Some(ref map) = layer.workspace_to_monitor_force_assignment {
        cfg.workspace_to_monitor_force_assignment = map.clone();
    }
    if let Some(ref g) = layer.gaps {
        g.apply_into(&mut cfg.gaps);
    }
    if let Some(ref ffm) = layer.focus_follows_mouse {
        cfg.focus_follows_mouse = ffm.clone();
    }
    if let Some(ref cbs) = layer.on_window_detected {
        let target_os = profile.target_os();
        cfg.on_window_detected = cbs
            .iter()
            .filter(|cb| cb.os_filter.is_empty() || cb.os_filter.contains(&target_os))
            .cloned()
            .collect();
    }
    if let Some(ref ipc) = layer.ipc {
        cfg.ipc = ipc.clone();
    }
    if let Some(b) = layer.kde_modal_overlay {
        cfg.linux = LinuxConfig {
            use_physical_preset: cfg.linux.use_physical_preset,
            kde: KdeConfig { modal_overlay: b },
        };
    }
    if let Some(ref w) = layer.windows_override {
        cfg.windows = w.clone();
    }
}

fn finalize_exec(
    profile: TargetProfile,
    tracker: &ProfileBuildTracker,
    inherited_env: &BTreeMap<String, String>,
    emit_profile_warnings: bool,
    sink: &mut DiagnosticSink,
) -> ExecConfig {
    let shell = tracker.exec_shell.clone().unwrap_or_else(|| {
        if profile == TargetProfile::Windows {
            vec![
                "pwsh.exe".to_owned(),
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
            ]
        } else {
            vec!["/bin/bash".to_owned(), "-c".to_owned()]
        }
    });

    let inherit_env_vars = tracker.exec_inherit.unwrap_or(true);
    let env_vars = tracker.exec_env_vars.clone().unwrap_or_default();

    let mut resolved_env = if inherit_env_vars {
        inherited_env.clone()
    } else {
        BTreeMap::new()
    };

    // TDD.md §4.2: on macOS, prepend Homebrew PATH whenever BOTH exec.inherit-env-vars AND
    // exec.env-vars are omitted (even if exec.shell is set).
    if profile == TargetProfile::MacOs
        && tracker.exec_inherit.is_none()
        && tracker.exec_env_vars.is_none()
    {
        let existing = inherited_env.get("PATH").map_or("", String::as_str);
        let new_path = format!("/opt/homebrew/bin:/opt/homebrew/sbin:{existing}");
        resolved_env.insert("PATH".to_owned(), new_path);
    } else {
        for (k, v) in &env_vars {
            resolved_env.insert(k.clone(), v.clone());
        }
    }

    if emit_profile_warnings && profile == TargetProfile::Windows && !inherit_env_vars {
        let upper_keys: BTreeSet<String> = resolved_env
            .keys()
            .map(|k| k.to_ascii_uppercase())
            .collect();
        let missing: Vec<&str> = ["SYSTEMROOT", "COMSPEC", "WINDIR", "PATHEXT"]
            .into_iter()
            .filter(|req| !upper_keys.contains(*req))
            .collect();
        if !missing.is_empty() {
            sink.warn(
                "exec.inherit-env-vars",
                None,
                Some(profile),
                format!(
                    "exec.inherit-env-vars = false on Windows omits required system variables ({}); child processes may fail to start",
                    missing.join(", ")
                ),
            );
        }
    }

    ExecConfig {
        inherit_env_vars,
        env_vars,
        shell,
        resolved_env,
    }
}

fn derive_v1_persistent_workspaces(cfg: &SynthesizedConfig) -> Vec<LogicalWorkspaceName> {
    let mut out = Vec::new();
    let mut push_unique = |name: LogicalWorkspaceName| {
        if !out.contains(&name) {
            out.push(name);
        }
    };

    for mode in cfg.modes.values() {
        for binding in mode.bindings.values() {
            for cmd in binding.commands.flatten() {
                match cmd {
                    CmdArgs::Workspace { target, .. }
                    | CmdArgs::MoveNodeToWorkspace { target, .. } => {
                        if let WorkspaceTarget::Direct(ws) = target {
                            push_unique(ws.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    for ws in cfg.workspace_to_monitor_force_assignment.keys() {
        push_unique(ws.clone());
    }
    out
}

fn run_post_overlay_checks(
    profile: TargetProfile,
    cfg: &mut SynthesizedConfig,
    opts: &ParseOptions,
    has_key_notation_entries: bool,
    emit_profile_warnings: bool,
    sink: &mut DiagnosticSink,
) {
    // Cross-field error: flatten + split.
    if cfg.enable_normalization_flatten_containers && config_contains_split(cfg) {
        sink.error(
            "",
            None,
            Some(profile),
            "The config contains:\n1. usage of 'split' command\n2. enable-normalization-flatten-containers = true\nThese two settings don't play nicely together. 'split' command has no effect when enable-normalization-flatten-containers is enabled.\n\nMy recommendation: keep the normalizations enabled, and prefer 'join-with' over 'split'.",
        );
    }

    // Runtime restart warning for experimental-native-tabs: retain startup value (TDD.md §4.2).
    if profile == opts.active_profile
        && let Some(running) = opts.running_experimental_native_tabs
        && running != cfg.experimental_native_tabs
    {
        sink.warn(
            "experimental-native-tabs",
            None,
            Some(profile),
            format!(
                "Restart AeroGrid to change it from {running} to {}",
                cfg.experimental_native_tabs
            ),
        );
        cfg.experimental_native_tabs = running;
    }

    if !emit_profile_warnings {
        return;
    }

    // Non-default macOS-only keys on Linux/Windows.
    if profile != TargetProfile::MacOs {
        if cfg.automatically_unhide_macos_hidden_apps {
            sink.warn(
                "automatically-unhide-macos-hidden-apps",
                None,
                Some(profile),
                "'automatically-unhide-macos-hidden-apps' is macOS-only and has no effect on this platform",
            );
        }
        if cfg.experimental_native_tabs {
            sink.warn(
                "experimental-native-tabs",
                None,
                Some(profile),
                "'experimental-native-tabs' is macOS-only and has no effect on this platform",
            );
        }
    }

    // Linux logical-keysym warning when key-notation-to-key-code is set without use-physical-preset.
    if profile.is_linux() && has_key_notation_entries && !cfg.key_mapping.use_physical_preset {
        sink.warn(
            "key-mapping.key-notation-to-key-code",
            None,
            Some(profile),
            "Linux resolves XKB logical keysyms by default; set `[os.linux.key-mapping] use-physical-preset = true` to apply physical key-code overrides",
        );
    }

    check_backend_capabilities_warnings(profile, cfg, sink);
}

fn check_backend_capabilities_warnings(
    profile: TargetProfile,
    cfg: &SynthesizedConfig,
    sink: &mut DiagnosticSink,
) {
    let caps = profile.default_capabilities();
    if cfg.focus_follows_mouse.enabled && !caps.contains(BackendCapabilities::FOCUS_FOLLOWS_MOUSE) {
        sink.warn(
            "focus-follows-mouse.enabled",
            None,
            Some(profile),
            format!(
                "focus-follows-mouse is unsupported on {} and will be ignored",
                profile.as_str()
            ),
        );
    }

    if !caps.contains(BackendCapabilities::MODAL_SINGLE_KEYS) && !cfg.linux.kde.modal_overlay {
        let has_bare_key = cfg
            .modes
            .values()
            .flat_map(|m| m.bindings.values())
            .any(|b| b.modifiers.is_empty());
        if has_bare_key {
            sink.warn(
                "mode",
                None,
                Some(profile),
                format!(
                    "{} cannot grab bare single-key modal bindings natively; enable `[os.linux.kde] modal-overlay = true` or use modifier chords",
                    profile.as_str()
                ),
            );
        }
    }

    if !caps.contains(BackendCapabilities::POINTER_WARP) && config_contains_move_mouse(cfg) {
        sink.warn(
            "",
            None,
            Some(profile),
            format!(
                "'move-mouse' requires POINTER_WARP which is unsupported on {}",
                profile.as_str()
            ),
        );
    }
}

fn config_contains_split(cfg: &SynthesizedConfig) -> bool {
    for mode in cfg.modes.values() {
        for binding in mode.bindings.values() {
            if binding
                .commands
                .flatten()
                .iter()
                .any(|c| matches!(c, CmdArgs::Split { .. }))
            {
                return true;
            }
        }
    }
    false
}

fn config_contains_move_mouse(cfg: &SynthesizedConfig) -> bool {
    let base_shells = [
        &cfg.after_startup_command,
        &cfg.on_focus_changed,
        &cfg.on_focused_monitor_changed,
        &cfg.on_mode_changed,
    ]
    .into_iter()
    .chain(
        cfg.modes
            .values()
            .flat_map(|m| m.bindings.values().map(|b| &b.commands)),
    )
    .chain(cfg.on_window_detected.iter().map(|cb| &cb.run))
    .chain(
        cfg.on_window_detected
            .iter()
            .filter_map(|cb| match &cb.matcher {
                WindowDetectedMatcher::Command(sh) => Some(sh),
                WindowDetectedMatcher::Legacy(_) => None,
            }),
    );

    for shell in base_shells {
        if shell
            .flatten()
            .iter()
            .any(|c| matches!(c, CmdArgs::MoveMouse { .. }))
        {
            return true;
        }
    }
    false
}
