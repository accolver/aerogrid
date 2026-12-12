//! Format-variable expansion, `list-*` query execution, `test`/`test-not` evaluation,
//! `config` inspection (with `--read-only` redaction), `[[on-window-detected]]` matching,
//! and `SynthesizedConfig -> CoreSettings` synthesis (`TDD.md §4–§5`).

use std::collections::BTreeMap;
use std::path::Path;

use aero_cli_args::{
    AeroObjKind, AppFormatVar, CmdArgs, ConfigQueryMode, FormatError, FormatVar, InfixOperator,
    InterToken, InterVar, ListFormatSpec, MonitorFormatVar, MonitorIdFilter, PlainInterVar,
    Primitive, Shell, WindowFormatVar, WorkspaceFilter, WorkspaceFormatVar, format_rows,
    format_rows_json,
};
use aero_config::{
    DefaultRootLayoutConfig, DefaultRootOrientationConfig, LegacyWindowMatcher, SynthesizedConfig,
    TargetProfile, WindowDetectedCallback, WindowDetectedMatcher, compile_case_insensitive_regex,
    resolve_monitor_description,
};
use aero_core::{
    CoreSettings, DefaultRootOrientation, GapConfig, LayoutKind, MonitorKey, Orientation,
    WindowKey, WindowPlacement, WorkspaceKey, WorldState,
};
use aero_platform::{MonitorInfo, Point};

/// Converts a synthesized config into [`CoreSettings`] for the current monitor topology.
#[must_use]
pub fn build_core_settings(config: &SynthesizedConfig, monitors: &[MonitorInfo]) -> CoreSettings {
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first());
    let gaps = if let Some(mon) = primary {
        GapConfig {
            inner_horizontal: config
                .gaps
                .inner_horizontal
                .resolve_for_monitor(mon, monitors),
            inner_vertical: config
                .gaps
                .inner_vertical
                .resolve_for_monitor(mon, monitors),
            outer_left: config.gaps.outer_left.resolve_for_monitor(mon, monitors),
            outer_right: config.gaps.outer_right.resolve_for_monitor(mon, monitors),
            outer_top: config.gaps.outer_top.resolve_for_monitor(mon, monitors),
            outer_bottom: config.gaps.outer_bottom.resolve_for_monitor(mon, monitors),
        }
    } else {
        GapConfig::default()
    };

    let mut force_assigned = BTreeMap::new();
    for (ws_name, descs) in &config.workspace_to_monitor_force_assignment {
        for desc in descs {
            if let Some(matched) = resolve_monitor_description(desc, monitors) {
                if let Some(idx) = monitors.iter().position(|m| m.id == matched.id) {
                    force_assigned.insert(ws_name.clone(), idx);
                    break;
                }
            }
        }
    }

    CoreSettings {
        flatten_containers: config.enable_normalization_flatten_containers,
        opposite_orientation: config
            .enable_normalization_opposite_orientation_for_nested_containers,
        default_root_layout: match config.default_root_container_layout {
            DefaultRootLayoutConfig::Tiles => LayoutKind::Tiles,
            DefaultRootLayoutConfig::Accordion => LayoutKind::Accordion,
        },
        default_root_orientation: match config.default_root_container_orientation {
            DefaultRootOrientationConfig::Horizontal => DefaultRootOrientation::Horizontal,
            DefaultRootOrientationConfig::Vertical => DefaultRootOrientation::Vertical,
            DefaultRootOrientationConfig::Auto => DefaultRootOrientation::Auto,
        },
        accordion_padding: config.accordion_padding,
        gaps,
        persistent_workspaces: config.persistent_workspaces.clone(),
        force_assigned_workspaces: force_assigned,
    }
}

/// Pure formatting context for `FormatVar` expansion.
#[derive(Debug)]
pub struct FormatContext<'a> {
    pub world: &'a WorldState,
    pub profile: TargetProfile,
    pub during_startup: bool,
}

/// Expands a [`FormatVar`] against a window row (`AeroObjKind::Window`).
pub fn expand_window_var(
    ctx: &FormatContext<'_>,
    wk: WindowKey,
    var: FormatVar,
) -> Result<Primitive, FormatError> {
    let Some(win) = ctx.world.windows().get(wk) else {
        return Err(FormatError::UnsupportedVar(var.as_str().to_owned()));
    };
    match var {
        FormatVar::Window(wvar) => Ok(expand_window_only_var(ctx, wk, wvar)),
        FormatVar::Workspace(wsvar) => {
            if let Some(ws) = ctx.world.window_workspace(wk) {
                expand_workspace_var(ctx, ws, FormatVar::Workspace(wsvar))
            } else {
                Ok(Primitive::String(String::new()))
            }
        }
        FormatVar::App(avar) => Ok(expand_app_fields(win.pid, &win.app_id, &win.app_name, avar)),
        FormatVar::Monitor(mvar) => {
            let mk = ctx
                .world
                .window_workspace(wk)
                .map(|ws| ctx.world.workspaces()[ws].monitor())
                .or_else(|| ctx.world.primary_monitor_key());
            if let Some(mk) = mk {
                expand_monitor_var(ctx, mk, mvar)
            } else {
                Ok(Primitive::String(String::new()))
            }
        }
    }
}

fn expand_window_only_var(
    ctx: &FormatContext<'_>,
    wk: WindowKey,
    var: WindowFormatVar,
) -> Primitive {
    let win = &ctx.world.windows()[wk];
    match var {
        WindowFormatVar::WindowId => Primitive::Int(i64::try_from(win.id.0).unwrap_or(i64::MAX)),
        WindowFormatVar::WindowIdNative => Primitive::Int(
            win.platform_handle()
                .map_or(0, |h| i64::try_from(h.0).unwrap_or(i64::MAX)),
        ),
        WindowFormatVar::WindowIsFullscreen => Primitive::Bool(
            win.is_fullscreen
                || matches!(win.placement(), WindowPlacement::NativeFullscreen { .. }),
        ),
        WindowFormatVar::WindowTitle => Primitive::String(win.title.clone()),
        WindowFormatVar::WindowLayout => {
            Primitive::String(window_layout_label(ctx.world, win.placement()).to_owned())
        }
        WindowFormatVar::WindowParentContainerLayout => {
            Primitive::String(window_parent_layout_label(ctx.world, win.placement()).to_owned())
        }
        WindowFormatVar::Os => Primitive::String(ctx.profile.target_os().as_str().to_owned()),
        WindowFormatVar::DuringStartup => Primitive::Bool(ctx.during_startup),
        WindowFormatVar::WaylandAppId => {
            if matches!(
                ctx.profile,
                TargetProfile::LinuxGnome | TargetProfile::LinuxKde
            ) {
                Primitive::String(win.app_id.clone())
            } else {
                Primitive::String(String::new())
            }
        }
        WindowFormatVar::X11WmClass => {
            if ctx.profile == TargetProfile::LinuxX11 {
                Primitive::String(win.app_id.clone())
            } else {
                Primitive::String(String::new())
            }
        }
        WindowFormatVar::Win32ExeName => {
            if ctx.profile == TargetProfile::Windows {
                Primitive::String(win.app_id.clone())
            } else {
                Primitive::String(String::new())
            }
        }
        WindowFormatVar::X11WmInstance
        | WindowFormatVar::X11WindowRole
        | WindowFormatVar::Win32ClassName
        | WindowFormatVar::Win32Aumid
        | WindowFormatVar::MacosAxSubrole => Primitive::String(String::new()),
    }
}

fn window_layout_label(world: &WorldState, placement: WindowPlacement) -> &'static str {
    match placement {
        WindowPlacement::Floating { .. } => "floating",
        WindowPlacement::Tiling { parent } => container_layout_label(world, parent),
        WindowPlacement::NativeFullscreen { .. } => "fullscreen",
        WindowPlacement::NativeMinimized { .. } => "minimized",
        WindowPlacement::NativeHiddenApp { .. } => "hidden",
        WindowPlacement::Popup => "popup",
    }
}

fn window_parent_layout_label(world: &WorldState, placement: WindowPlacement) -> &'static str {
    match placement {
        WindowPlacement::Tiling { parent } => container_layout_label(world, parent),
        _ => "floating",
    }
}

fn container_layout_label(world: &WorldState, ck: aero_core::ContainerKey) -> &'static str {
    let Some(c) = world.containers().get(ck) else {
        return "h_tiles";
    };
    match (c.orientation, c.layout) {
        (Orientation::Horizontal, LayoutKind::Tiles) => "h_tiles",
        (Orientation::Vertical, LayoutKind::Tiles) => "v_tiles",
        (Orientation::Horizontal, LayoutKind::Accordion) => "h_accordion",
        (Orientation::Vertical, LayoutKind::Accordion) => "v_accordion",
    }
}

/// Expands a [`FormatVar`] against a workspace row (`AeroObjKind::Workspace`).
pub fn expand_workspace_var(
    ctx: &FormatContext<'_>,
    ws: WorkspaceKey,
    var: FormatVar,
) -> Result<Primitive, FormatError> {
    let Some(node) = ctx.world.workspaces().get(ws) else {
        return Err(FormatError::UnsupportedVar(var.as_str().to_owned()));
    };
    match var {
        FormatVar::Workspace(wsvar) => Ok(match wsvar {
            WorkspaceFormatVar::Workspace => Primitive::String(node.name.as_str().to_owned()),
            WorkspaceFormatVar::WorkspaceIsFocused => {
                Primitive::Bool(ctx.world.global_focus().workspace == ws)
            }
            WorkspaceFormatVar::WorkspaceIsVisible => {
                Primitive::Bool(ctx.world.is_workspace_visible(ws))
            }
            WorkspaceFormatVar::WorkspaceRootContainerLayout => {
                Primitive::String(container_layout_label(ctx.world, node.root_tiling()).to_owned())
            }
        }),
        FormatVar::Monitor(mvar) => expand_monitor_var(ctx, node.monitor(), mvar),
        FormatVar::Window(_) | FormatVar::App(_) => {
            Err(FormatError::UnsupportedVar(var.as_str().to_owned()))
        }
    }
}

/// Expands a [`FormatVar`] against a monitor row (`AeroObjKind::Monitor`).
pub fn expand_monitor_var(
    ctx: &FormatContext<'_>,
    mk: MonitorKey,
    var: MonitorFormatVar,
) -> Result<Primitive, FormatError> {
    let Some(node) = ctx.world.monitors().get(mk) else {
        return Err(FormatError::UnsupportedVar(var.as_str().to_owned()));
    };
    let one_based = ctx
        .world
        .monitor_order()
        .iter()
        .position(|&k| k == mk)
        .map_or(1, |idx| idx + 1);
    let idx_i64 = i64::try_from(one_based).unwrap_or(i64::MAX);
    Ok(match var {
        MonitorFormatVar::MonitorId | MonitorFormatVar::MonitorAppkitNsscreenScreensId => {
            Primitive::Int(idx_i64)
        }
        MonitorFormatVar::MonitorName => Primitive::String(node.info.name.clone()),
        MonitorFormatVar::MonitorIsMain => Primitive::Bool(node.info.is_primary),
    })
}

fn expand_app_fields(pid: u32, app_id: &str, app_name: &str, var: AppFormatVar) -> Primitive {
    match var {
        AppFormatVar::AppBundleId => Primitive::String(app_id.to_owned()),
        AppFormatVar::AppName => Primitive::String(app_name.to_owned()),
        AppFormatVar::AppPid => Primitive::Int(i64::from(pid)),
        AppFormatVar::AppExecPath | AppFormatVar::AppBundlePath => Primitive::String(String::new()),
    }
}

/// Evaluates `test` / `test-not` predicate (`0` = true, `1` = false, `2` = error).
pub fn eval_test_predicate(
    ctx: &FormatContext<'_>,
    target_window: Option<WindowKey>,
    target_workspace: WorkspaceKey,
    lhs: FormatVar,
    op: InfixOperator,
    rhs: &str,
    negate: bool,
) -> Result<bool, String> {
    let prim = match lhs {
        FormatVar::Window(_) | FormatVar::App(_) => {
            let wk = target_window
                .ok_or_else(|| "test requires a focused or target window".to_owned())?;
            expand_window_var(ctx, wk, lhs).map_err(|e| e.to_string())?
        }
        FormatVar::Workspace(_) => {
            expand_workspace_var(ctx, target_workspace, lhs).map_err(|e| e.to_string())?
        }
        FormatVar::Monitor(mvar) => {
            let mk = ctx.world.workspaces()[target_workspace].monitor();
            expand_monitor_var(ctx, mk, mvar).map_err(|e| e.to_string())?
        }
    };
    let lhs_str = prim.to_display_string();
    let matched = match op {
        InfixOperator::Equals => lhs_str == rhs,
        InfixOperator::MatchesRegex => {
            let re = compile_case_insensitive_regex(rhs)
                .map_err(|err| format!("Invalid regex '{rhs}': {err}"))?;
            re.is_match(&lhs_str)
        }
    };
    Ok(if negate { !matched } else { matched })
}

/// Executes `list-windows` formatting against `WorldState`.
#[allow(clippy::too_many_arguments)]
pub fn run_list_windows(
    ctx: &FormatContext<'_>,
    monitors: &[MonitorIdFilter],
    focused_only: bool,
    workspaces: &[WorkspaceFilter],
    pid: Option<i32>,
    app_bundle_id: Option<&str>,
    format: &ListFormatSpec,
    output_only_count: bool,
    json: bool,
    pointer: Option<Point>,
) -> Result<String, String> {
    let mut rows: Vec<WindowKey> = Vec::new();
    if focused_only {
        if let Some(wk) = ctx.world.global_focus().window {
            rows.push(wk);
        }
    } else {
        for (wk, win) in ctx.world.windows() {
            if !win.is_focusable_inhabited() {
                continue;
            }
            if !window_matches_filters(
                ctx.world,
                wk,
                monitors,
                workspaces,
                pid,
                app_bundle_id,
                pointer,
            ) {
                continue;
            }
            rows.push(wk);
        }
        rows.sort_by_key(|&wk| ctx.world.windows()[wk].id);
    }

    if output_only_count {
        return Ok(rows.len().to_string());
    }
    if json {
        format_rows_json(
            &rows,
            &format.tokens,
            AeroObjKind::Window,
            format.is_default,
            |&wk, fv| expand_window_var(ctx, wk, fv),
        )
        .map_err(|e| e.to_string())
    } else {
        format_rows(&rows, &format.tokens, AeroObjKind::Window, |&wk, fv| {
            expand_window_var(ctx, wk, fv)
        })
        .map(|lines| lines.join("\n"))
        .map_err(|e| e.to_string())
    }
}

fn window_matches_filters(
    world: &WorldState,
    wk: WindowKey,
    monitors: &[MonitorIdFilter],
    workspaces: &[WorkspaceFilter],
    pid: Option<i32>,
    app_bundle_id: Option<&str>,
    pointer: Option<Point>,
) -> bool {
    let win = &world.windows()[wk];
    if let Some(want_pid) = pid {
        if i32::try_from(win.pid).ok() != Some(want_pid) {
            return false;
        }
    }
    if let Some(want_app) = app_bundle_id {
        if win.app_id != want_app {
            return false;
        }
    }
    let win_ws = world.window_workspace(wk);
    if !workspaces.is_empty() {
        let Some(ws) = win_ws else {
            return false;
        };
        if !workspaces
            .iter()
            .any(|f| workspace_matches_filter(world, ws, f))
        {
            return false;
        }
    }
    if !monitors.is_empty() {
        let Some(mk) = win_ws.map(|ws| world.workspaces()[ws].monitor()) else {
            return false;
        };
        if !monitors
            .iter()
            .any(|f| monitor_matches_filter(world, mk, *f, pointer))
        {
            return false;
        }
    }
    true
}

/// Executes `list-workspaces` formatting against `WorldState`.
#[allow(clippy::too_many_arguments)]
pub fn run_list_workspaces(
    ctx: &FormatContext<'_>,
    on_monitors: &[MonitorIdFilter],
    visible: Option<bool>,
    empty: Option<bool>,
    format: &ListFormatSpec,
    output_only_count: bool,
    json: bool,
    pointer: Option<Point>,
) -> Result<String, String> {
    let mut rows: Vec<WorkspaceKey> = Vec::new();
    for &ws in ctx.world.workspace_by_name().values() {
        let mk = ctx.world.workspaces()[ws].monitor();
        if !on_monitors.is_empty()
            && !on_monitors
                .iter()
                .any(|f| monitor_matches_filter(ctx.world, mk, *f, pointer))
        {
            continue;
        }
        if let Some(want_vis) = visible {
            if ctx.world.is_workspace_visible(ws) != want_vis {
                continue;
            }
        }
        if let Some(want_empty) = empty {
            if ctx.world.is_workspace_effectively_empty(ws) != want_empty {
                continue;
            }
        }
        rows.push(ws);
    }

    if output_only_count {
        return Ok(rows.len().to_string());
    }
    if json {
        format_rows_json(
            &rows,
            &format.tokens,
            AeroObjKind::Workspace,
            format.is_default,
            |&ws, fv| expand_workspace_var(ctx, ws, fv),
        )
        .map_err(|e| e.to_string())
    } else {
        format_rows(&rows, &format.tokens, AeroObjKind::Workspace, |&ws, fv| {
            expand_workspace_var(ctx, ws, fv)
        })
        .map(|lines| lines.join("\n"))
        .map_err(|e| e.to_string())
    }
}

/// Executes `list-monitors` formatting against `WorldState`.
pub fn run_list_monitors(
    ctx: &FormatContext<'_>,
    focused: Option<bool>,
    mouse: Option<bool>,
    format: &ListFormatSpec,
    output_only_count: bool,
    json: bool,
    pointer: Option<Point>,
) -> Result<String, String> {
    let focused_mk = ctx.world.workspaces()[ctx.world.global_focus().workspace].monitor();
    let mouse_mk = pointer.and_then(|pt| monitor_at_point(ctx.world, pt));
    let mut rows: Vec<MonitorKey> = Vec::new();
    for &mk in ctx.world.monitor_order() {
        if let Some(want_focused) = focused {
            if (mk == focused_mk) != want_focused {
                continue;
            }
        }
        if let Some(want_mouse) = mouse {
            let is_mouse = mouse_mk.unwrap_or(focused_mk) == mk;
            if is_mouse != want_mouse {
                continue;
            }
        }
        rows.push(mk);
    }

    if output_only_count {
        return Ok(rows.len().to_string());
    }
    if json {
        format_rows_json(
            &rows,
            &format.tokens,
            AeroObjKind::Monitor,
            format.is_default,
            |&mk, fv| match fv {
                FormatVar::Monitor(mvar) => expand_monitor_var(ctx, mk, mvar),
                _ => Err(FormatError::UnsupportedVar(fv.as_str().to_owned())),
            },
        )
        .map_err(|e| e.to_string())
    } else {
        format_rows(
            &rows,
            &format.tokens,
            AeroObjKind::Monitor,
            |&mk, fv| match fv {
                FormatVar::Monitor(mvar) => expand_monitor_var(ctx, mk, mvar),
                _ => Err(FormatError::UnsupportedVar(fv.as_str().to_owned())),
            },
        )
        .map(|lines| lines.join("\n"))
        .map_err(|e| e.to_string())
    }
}

/// Executes `list-apps` formatting against unique apps in `WorldState`.
pub fn run_list_apps(
    ctx: &FormatContext<'_>,
    macos_native_hidden: Option<bool>,
    format: &ListFormatSpec,
    output_only_count: bool,
    json: bool,
) -> Result<String, String> {
    let mut by_pid: BTreeMap<u32, (String, String, bool)> = BTreeMap::new();
    for (_wk, win) in ctx.world.windows() {
        let is_hidden = matches!(win.placement(), WindowPlacement::NativeHiddenApp { .. });
        let entry = by_pid
            .entry(win.pid)
            .or_insert_with(|| (win.app_id.clone(), win.app_name.clone(), is_hidden));
        if !is_hidden {
            entry.2 = false;
        }
    }
    let rows: Vec<(u32, String, String)> = by_pid
        .into_iter()
        .filter(|(_pid, (_, _, hidden))| macos_native_hidden.is_none_or(|want| *hidden == want))
        .map(|(pid, (id, name, _))| (pid, id, name))
        .collect();

    if output_only_count {
        return Ok(rows.len().to_string());
    }
    if json {
        format_rows_json(
            &rows,
            &format.tokens,
            AeroObjKind::App,
            format.is_default,
            |row, fv| match fv {
                FormatVar::App(avar) => Ok(expand_app_fields(row.0, &row.1, &row.2, avar)),
                _ => Err(FormatError::UnsupportedVar(fv.as_str().to_owned())),
            },
        )
        .map_err(|e| e.to_string())
    } else {
        format_rows(
            &rows,
            &format.tokens,
            AeroObjKind::App,
            |row, fv| match fv {
                FormatVar::App(avar) => Ok(expand_app_fields(row.0, &row.1, &row.2, avar)),
                _ => Err(FormatError::UnsupportedVar(fv.as_str().to_owned())),
            },
        )
        .map(|lines| lines.join("\n"))
        .map_err(|e| e.to_string())
    }
}

/// Executes `list-modes` formatting.
pub fn run_list_modes(
    config: &SynthesizedConfig,
    active_mode: Option<&str>,
    current_only: bool,
    output_only_count: bool,
    json: bool,
) -> Result<String, String> {
    let modes: Vec<String> = if current_only {
        active_mode.map(|m| vec![m.to_owned()]).unwrap_or_default()
    } else {
        config.modes.keys().cloned().collect()
    };
    if output_only_count {
        return Ok(modes.len().to_string());
    }
    if json {
        let objs: Vec<BTreeMap<&'static str, String>> = modes
            .into_iter()
            .map(|m| {
                let mut map = BTreeMap::new();
                map.insert("mode-id", m);
                map
            })
            .collect();
        serde_json::to_string(&objs).map_err(|e| e.to_string())
    } else {
        Ok(modes.join("\n"))
    }
}

/// Executes `config` inspection command with strict `--read-only` secret redaction (`TDD.md §5.1`).
pub fn run_config_query(
    config: &SynthesizedConfig,
    config_path: Option<&Path>,
    mode: &ConfigQueryMode,
    read_only: bool,
) -> Result<String, String> {
    match mode {
        ConfigQueryMode::ConfigPath => Ok(config_path.map_or_else(
            || "<built-in default>".to_owned(),
            |p| p.display().to_string(),
        )),
        ConfigQueryMode::MajorKeys => Ok([
            "accordion-padding",
            "auto-reload-config",
            "config-version",
            "default-root-container-layout",
            "default-root-container-orientation",
            "enable-normalization-flatten-containers",
            "enable-normalization-opposite-orientation-for-nested-containers",
            "exec",
            "gaps",
            "ipc",
            "key-mapping",
            "mode",
            "on-window-detected",
            "persistent-workspaces",
            "start-at-login",
            "workspace-to-monitor-force-assignment",
        ]
        .join("\n")),
        ConfigQueryMode::AllKeys => Ok([
            "accordion-padding",
            "after-startup-command",
            "auto-reload-config",
            "automatically-unhide-macos-hidden-apps",
            "config-version",
            "default-root-container-layout",
            "default-root-container-orientation",
            "enable-normalization-flatten-containers",
            "enable-normalization-opposite-orientation-for-nested-containers",
            "exec",
            "exec-on-workspace-change",
            "experimental-native-tabs",
            "focus-follows-mouse",
            "gaps",
            "ipc",
            "key-mapping",
            "mode",
            "on-focus-changed",
            "on-focused-monitor-changed",
            "on-mode-changed",
            "on-window-detected",
            "persistent-workspaces",
            "start-at-login",
            "workspace-to-monitor-force-assignment",
        ]
        .join("\n")),
        ConfigQueryMode::GetKey { key, json, keys } => {
            if read_only && (key == "exec" || key.starts_with("exec.env-vars")) {
                return Err(format!(
                    "config key '{key}' is redacted in --read-only mode"
                ));
            }
            let val = lookup_config_key(config, key, read_only)?;
            if *keys {
                if let Some(obj) = val.as_object() {
                    let key_list: Vec<&str> = obj.keys().map(String::as_str).collect();
                    return Ok(if *json {
                        serde_json::to_string(&key_list).map_err(|e| e.to_string())?
                    } else {
                        key_list.join("\n")
                    });
                }
            }
            if *json {
                serde_json::to_string(&val).map_err(|e| e.to_string())
            } else {
                Ok(match val {
                    serde_json::Value::String(s) => s,
                    serde_json::Value::Bool(b) => b.to_string(),
                    serde_json::Value::Number(n) => n.to_string(),
                    other => serde_json::to_string(&other).map_err(|e| e.to_string())?,
                })
            }
        }
    }
}

fn lookup_config_key(
    config: &SynthesizedConfig,
    key: &str,
    read_only: bool,
) -> Result<serde_json::Value, String> {
    let mut cfg = config.clone();
    if read_only {
        cfg.exec.env_vars.clear();
        cfg.exec.resolved_env.clear();
    }
    let val = match key {
        "config-version" => serde_json::json!(match cfg.version {
            aero_config::ConfigVersion::V1 => 1,
            aero_config::ConfigVersion::V2 => 2,
        }),
        "accordion-padding" => serde_json::json!(cfg.accordion_padding),
        "after-startup-command" => {
            serde_json::to_value(&cfg.after_startup_command).map_err(|e| e.to_string())?
        }
        "auto-reload-config" => serde_json::json!(cfg.auto_reload_config),
        "automatically-unhide-macos-hidden-apps" => {
            serde_json::json!(cfg.automatically_unhide_macos_hidden_apps)
        }
        "default-root-container-layout" => {
            serde_json::to_value(cfg.default_root_container_layout).map_err(|e| e.to_string())?
        }
        "default-root-container-orientation" => {
            serde_json::to_value(cfg.default_root_container_orientation)
                .map_err(|e| e.to_string())?
        }
        "start-at-login" => serde_json::json!(cfg.start_at_login),
        "enable-normalization-flatten-containers" => {
            serde_json::json!(cfg.enable_normalization_flatten_containers)
        }
        "enable-normalization-opposite-orientation-for-nested-containers" => {
            serde_json::json!(cfg.enable_normalization_opposite_orientation_for_nested_containers)
        }
        "exec-on-workspace-change" => serde_json::json!(cfg.exec_on_workspace_change),
        "experimental-native-tabs" => serde_json::json!(cfg.experimental_native_tabs),
        "focus-follows-mouse" => {
            serde_json::to_value(&cfg.focus_follows_mouse).map_err(|e| e.to_string())?
        }
        "key-mapping" => serde_json::to_value(&cfg.key_mapping).map_err(|e| e.to_string())?,
        "on-focus-changed" => {
            serde_json::to_value(&cfg.on_focus_changed).map_err(|e| e.to_string())?
        }
        "on-focused-monitor-changed" => {
            serde_json::to_value(&cfg.on_focused_monitor_changed).map_err(|e| e.to_string())?
        }
        "on-mode-changed" => {
            serde_json::to_value(&cfg.on_mode_changed).map_err(|e| e.to_string())?
        }
        "on-window-detected" => {
            serde_json::to_value(&cfg.on_window_detected).map_err(|e| e.to_string())?
        }
        "persistent-workspaces" => serde_json::json!(cfg.persistent_workspaces),
        "workspace-to-monitor-force-assignment" => {
            serde_json::to_value(&cfg.workspace_to_monitor_force_assignment)
                .map_err(|e| e.to_string())?
        }
        "gaps" => serde_json::to_value(&cfg.gaps).map_err(|e| e.to_string())?,
        "ipc" => serde_json::to_value(&cfg.ipc).map_err(|e| e.to_string())?,
        "mode" => serde_json::to_value(&cfg.modes).map_err(|e| e.to_string())?,
        "exec" => serde_json::to_value(&cfg.exec).map_err(|e| e.to_string())?,
        _ => return Err(format!("Unknown config key '{key}'")),
    };
    Ok(val)
}

/// Evaluates `echo` interpolation tokens against `target_window` / `target_workspace`.
pub fn format_echo_args(
    ctx: &FormatContext<'_>,
    target_window: Option<WindowKey>,
    target_workspace: WorkspaceKey,
    args: &[Vec<InterToken<InterVar>>],
) -> Result<String, String> {
    let mut rendered = Vec::with_capacity(args.len());
    for tokens in args {
        let mut word = String::new();
        for tok in tokens {
            match tok {
                InterToken::Literal(lit) => word.push_str(lit),
                InterToken::InterVar(InterVar::Plain(PlainInterVar::Newline)) => word.push('\n'),
                InterToken::InterVar(InterVar::Plain(PlainInterVar::Tab)) => word.push('\t'),
                InterToken::InterVar(InterVar::Plain(PlainInterVar::RightPadding)) => {
                    return Err("'right-padding' cannot be used in echo".to_owned());
                }
                InterToken::InterVar(InterVar::Format(fv)) => {
                    let prim = match fv {
                        FormatVar::Window(_) | FormatVar::App(_) => {
                            let wk = target_window.ok_or_else(|| {
                                "echo format variable requires a target window".to_owned()
                            })?;
                            expand_window_var(ctx, wk, *fv).map_err(|e| e.to_string())?
                        }
                        FormatVar::Workspace(_) => expand_workspace_var(ctx, target_workspace, *fv)
                            .map_err(|e| e.to_string())?,
                        FormatVar::Monitor(mvar) => {
                            let mk = ctx.world.workspaces()[target_workspace].monitor();
                            expand_monitor_var(ctx, mk, *mvar).map_err(|e| e.to_string())?
                        }
                    };
                    word.push_str(&prim.to_display_string());
                }
            }
        }
        rendered.push(word);
    }
    Ok(rendered.join(" "))
}

/// Returns `true` if `callback` references `window-title` (eligible for the 500ms title-hydration gate).
#[must_use]
pub fn callback_references_window_title(cb: &WindowDetectedCallback) -> bool {
    match &cb.matcher {
        WindowDetectedMatcher::Legacy(m) => m.window_title_regex_substring.is_some(),
        WindowDetectedMatcher::Command(shell) => shell_references_window_title(shell),
    }
}

fn shell_references_window_title(shell: &Shell<CmdArgs>) -> bool {
    match shell {
        Shell::Cmd(CmdArgs::Test { lhs, .. } | CmdArgs::TestNot { lhs, .. }) => {
            *lhs == FormatVar::Window(WindowFormatVar::WindowTitle)
        }
        Shell::Empty | Shell::Cmd(_) => false,
        Shell::Seq(items) | Shell::Pipe(items) | Shell::And(items) | Shell::Or(items) => {
            items.iter().any(shell_references_window_title)
        }
    }
}

/// Evaluates whether a `[[on-window-detected]]` callback's matcher matches window `wk`.
pub fn callback_matches_window(
    ctx: &FormatContext<'_>,
    cb: &WindowDetectedCallback,
    wk: WindowKey,
) -> bool {
    if !cb.os_filter.is_empty() && !cb.os_filter.contains(&ctx.profile.target_os()) {
        return false;
    }
    match &cb.matcher {
        WindowDetectedMatcher::Legacy(legacy) => legacy_matcher_matches(ctx, legacy, wk),
        WindowDetectedMatcher::Command(shell) => {
            let ws = ctx
                .world
                .window_workspace(wk)
                .unwrap_or(ctx.world.global_focus().workspace);
            eval_matcher_shell(ctx, shell, wk, ws)
        }
    }
}

fn legacy_matcher_matches(
    ctx: &FormatContext<'_>,
    legacy: &LegacyWindowMatcher,
    wk: WindowKey,
) -> bool {
    let Some(win) = ctx.world.windows().get(wk) else {
        return false;
    };
    if let Some(ref want_app) = legacy.app_id {
        if &win.app_id != want_app {
            return false;
        }
    }
    if let Some(ref want_ws) = legacy.workspace {
        let cur_ws = ctx
            .world
            .window_workspace(wk)
            .map(|ws| ctx.world.workspaces()[ws].name.as_str());
        if cur_ws != Some(want_ws.as_str()) {
            return false;
        }
    }
    if let Some(want_startup) = legacy.during_aerospace_startup {
        if ctx.during_startup != want_startup {
            return false;
        }
    }
    if let Some(ref pat) = legacy.app_name_regex_substring {
        let Ok(re) = compile_case_insensitive_regex(pat) else {
            return false;
        };
        if !re.is_match(&win.app_name) {
            return false;
        }
    }
    if let Some(ref pat) = legacy.window_title_regex_substring {
        let Ok(re) = compile_case_insensitive_regex(pat) else {
            return false;
        };
        if !re.is_match(&win.title) {
            return false;
        }
    }
    true
}

fn eval_matcher_shell(
    ctx: &FormatContext<'_>,
    shell: &Shell<CmdArgs>,
    wk: WindowKey,
    ws: WorkspaceKey,
) -> bool {
    match shell {
        Shell::Empty | Shell::Cmd(CmdArgs::True) => true,
        Shell::Cmd(CmdArgs::Test { lhs, op, rhs }) => {
            eval_test_predicate(ctx, Some(wk), ws, *lhs, *op, rhs, false).unwrap_or(false)
        }
        Shell::Cmd(CmdArgs::TestNot { lhs, op, rhs }) => {
            eval_test_predicate(ctx, Some(wk), ws, *lhs, *op, rhs, true).unwrap_or(false)
        }
        Shell::And(items) => items
            .iter()
            .all(|item| eval_matcher_shell(ctx, item, wk, ws)),
        Shell::Or(items) => items
            .iter()
            .any(|item| eval_matcher_shell(ctx, item, wk, ws)),
        Shell::Seq(items) | Shell::Pipe(items) => items
            .last()
            .is_none_or(|last| eval_matcher_shell(ctx, last, wk, ws)),
        Shell::Cmd(_) => false,
    }
}

fn workspace_matches_filter(
    world: &WorldState,
    ws: WorkspaceKey,
    filter: &WorkspaceFilter,
) -> bool {
    match filter {
        WorkspaceFilter::Focused => world.global_focus().workspace == ws,
        WorkspaceFilter::Visible => world.is_workspace_visible(ws),
        WorkspaceFilter::Name(name) => &world.workspaces()[ws].name == name,
    }
}

fn monitor_matches_filter(
    world: &WorldState,
    mk: MonitorKey,
    filter: MonitorIdFilter,
    pointer: Option<Point>,
) -> bool {
    let focused_mk = world.workspaces()[world.global_focus().workspace].monitor();
    match filter {
        MonitorIdFilter::All => true,
        MonitorIdFilter::Focused => mk == focused_mk,
        MonitorIdFilter::Mouse => {
            let mouse_mk = pointer
                .and_then(|pt| monitor_at_point(world, pt))
                .unwrap_or(focused_mk);
            mk == mouse_mk
        }
        MonitorIdFilter::Index(one_based) => {
            let Some(idx) = one_based
                .checked_sub(1)
                .and_then(|v| usize::try_from(v).ok())
            else {
                return false;
            };
            world.monitor_order().get(idx).copied() == Some(mk)
        }
    }
}

#[must_use]
pub fn monitor_at_point(world: &WorldState, pt: Point) -> Option<MonitorKey> {
    world
        .monitor_order()
        .iter()
        .copied()
        .find(|&mk| world.monitors()[mk].info.rect.contains_point(pt))
}
