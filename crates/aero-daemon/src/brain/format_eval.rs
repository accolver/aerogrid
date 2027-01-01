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
    DefaultAccordionOrientationConfig, DefaultRootLayoutConfig, DefaultRootOrientationConfig,
    LegacyWindowMatcher, SynthesizedConfig, TargetProfile, WindowDetectedCallback,
    WindowDetectedMatcher, compile_case_insensitive_regex, resolve_monitor_description,
};
use aero_core::{
    CoreSettings, DefaultAccordionOrientation, DefaultRootOrientation, GapConfig, LayoutKind,
    MonitorKey, Orientation, WindowKey, WindowPlacement, WorkspaceKey, WorldState,
};
use aero_platform::{MonitorInfo, Point};

fn resolve_gaps(
    config: &SynthesizedConfig,
    monitors: &[MonitorInfo],
) -> (GapConfig, Vec<GapConfig>) {
    let resolve = |mon: &MonitorInfo, monitors: &[MonitorInfo]| GapConfig {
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
    };
    match monitors {
        [] => return (GapConfig::default(), Vec::new()),
        [only] => return (resolve(only, monitors), Vec::new()),
        _ => {}
    }

    // Wayland screen order need not be spatial. Keep the permutation local:
    // CLI and workspace assignments still index the original snapshot.
    let mut order: Vec<_> = (0..monitors.len()).collect();
    order.sort_by_key(|&i| {
        let m = &monitors[i];
        (m.rect.x, m.rect.y, &m.id)
    });
    let spatial: Vec<_> = order
        .iter()
        .map(|&i| {
            // The resolver compares IDs, but real IDs may be absent or duplicated.
            // Use snapshot identity only after tie-breaking on the original ID.
            let mut m = monitors[i].clone();
            m.id = i.to_string();
            m
        })
        .collect();
    let mut gaps = vec![GapConfig::default(); monitors.len()];
    for (index, mon) in order.into_iter().zip(&spatial) {
        gaps[index] = resolve(mon, &spatial);
    }
    let first = gaps[0];
    if gaps.iter().all(|&g| g == first) {
        (first, Vec::new())
    } else {
        (GapConfig::default(), gaps)
    }
}

/// Converts a synthesized config into [`CoreSettings`] for the current monitor topology.
#[must_use]
pub fn build_core_settings(config: &SynthesizedConfig, monitors: &[MonitorInfo]) -> CoreSettings {
    let (gaps, monitor_gaps) = resolve_gaps(config, monitors);

    let mut force_assigned = BTreeMap::new();
    for (ws_name, descs) in &config.workspace_to_monitor_force_assignment {
        for desc in descs {
            if let Some(matched) = resolve_monitor_description(desc, monitors)
                && let Some(idx) = monitors.iter().position(|m| m.id == matched.id)
            {
                force_assigned.insert(ws_name.clone(), idx);
                break;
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
        default_accordion_orientation: match config.default_accordion_orientation {
            DefaultAccordionOrientationConfig::Auto => DefaultAccordionOrientation::Auto,
            DefaultAccordionOrientationConfig::Horizontal => {
                DefaultAccordionOrientation::Horizontal
            }
            DefaultAccordionOrientationConfig::Vertical => DefaultAccordionOrientation::Vertical,
            DefaultAccordionOrientationConfig::Inherit => DefaultAccordionOrientation::Inherit,
        },
        accordion_padding: config.accordion_padding,
        gaps,
        monitor_gaps,
        persistent_workspaces: config.persistent_workspaces.clone(),
        force_assigned_workspaces: force_assigned,
        preferred_outputs: config
            .workspace_default_monitor
            .iter()
            .filter(|(name, id)| {
                !id.is_empty()
                    && !config
                        .workspace_to_monitor_force_assignment
                        .contains_key(*name)
            })
            .map(|(name, id)| (name.clone(), id.clone()))
            .collect(),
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
        MonitorFormatVar::MonitorId => Primitive::Int(idx_i64),
        MonitorFormatVar::MonitorAppkitNsscreenScreensId => Primitive::Int(
            node.info
                .appkit_screen_index
                .map_or(idx_i64, |index| i64::from(index.get())),
        ),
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
    let matched = match (prim, op) {
        (Primitive::Bool(b), InfixOperator::Equals) => {
            let parsed = match rhs {
                "true" => true,
                "false" => false,
                _ => return Err(format!("Can't convert String '{rhs}' to Bool")),
            };
            b == parsed
        }
        (Primitive::Bool(_), InfixOperator::MatchesRegex) => {
            return Err(format!(
                "Interpolation variable: '{}' has a type of Bool. The Bool type is not compatible with '~=' operator.",
                lhs.as_str()
            ));
        }
        (Primitive::Int(n), InfixOperator::Equals) => {
            let parsed = rhs
                .parse::<i64>()
                .map_err(|_| format!("Can't convert String '{rhs}' to Int"))?;
            n == parsed
        }
        (Primitive::Int(_), InfixOperator::MatchesRegex) => {
            return Err(format!(
                "Interpolation variable: '{}' has a type of Int. The Int type is not compatible with '~=' operator.",
                lhs.as_str()
            ));
        }
        (Primitive::String(s), InfixOperator::Equals) => s == rhs,
        (Primitive::String(s), InfixOperator::MatchesRegex) => {
            let re = compile_case_insensitive_regex(rhs)
                .map_err(|err| format!("Invalid regex '{rhs}': {err}"))?;
            re.is_match(&s)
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
        let Some(wk) = ctx.world.global_focus().window else {
            return Err("No window is focused".to_owned());
        };
        rows.push(wk);
    } else {
        validate_monitor_filters(ctx.world, monitors)?;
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
        rows.sort_by(|&a, &b| {
            let wa = &ctx.world.windows()[a];
            let wb = &ctx.world.windows()[b];
            (&wa.app_name, &wa.title, wa.id).cmp(&(&wb.app_name, &wb.title, wb.id))
        });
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
    if let Some(want_pid) = pid
        && i32::try_from(win.pid).ok() != Some(want_pid)
    {
        return false;
    }
    if let Some(want_app) = app_bundle_id
        && win.app_id != want_app
    {
        return false;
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
    validate_monitor_filters(ctx.world, on_monitors)?;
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
        if let Some(want_vis) = visible
            && ctx.world.is_workspace_visible(ws) != want_vis
        {
            continue;
        }
        if let Some(want_empty) = empty
            && ctx.world.is_workspace_effectively_empty(ws) != want_empty
        {
            continue;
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
        if let Some(want_focused) = focused
            && (mk == focused_mk) != want_focused
        {
            continue;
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
        vec![active_mode.unwrap_or("main").to_owned()]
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

/// Executes `config` inspection command matching upstream `ConfigCommand.swift` verbatim,
/// with strict `--read-only` secret redaction (`TDD.md §5.1`).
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
        ConfigQueryMode::MajorKeys => {
            let mut lines = Vec::with_capacity(config.modes.len() + 2);
            lines.push(".".to_owned());
            lines.push("mode".to_owned());
            for mode_name in config.modes.keys() {
                lines.push(format!("mode.{mode_name}.binding"));
            }
            Ok(lines.join("\n"))
        }
        ConfigQueryMode::AllKeys => {
            let config_map = build_config_map(config);
            let mut all_keys = Vec::new();
            config_map.dump_all_keys_recursive(".", &mut all_keys);
            Ok(all_keys.join("\n"))
        }
        ConfigQueryMode::GetKey { key, json, keys } => {
            if read_only && (key == "exec" || key.starts_with("exec.")) {
                return Err(format!(
                    "config key '{key}' is redacted in --read-only mode"
                ));
            }
            let key_path = parse_config_key_path(key)?;
            let root_map = build_config_map(config);
            let mut val = root_map.find(&key_path)?.clone();
            if *keys {
                val = match val {
                    ConfigMapValue::Scalar(scalar) => {
                        return Err(format!(
                            "--keys flag cannot be applied to scalar object '{}'",
                            scalar.upstream_debug()
                        ));
                    }
                    ConfigMapValue::Map(map) => ConfigMapValue::Array(
                        map.into_keys()
                            .map(|k| ConfigMapValue::Scalar(ConfigScalarValue::String(k)))
                            .collect(),
                    ),
                    ConfigMapValue::Array(array) => ConfigMapValue::Array(
                        (0..array.len())
                            .map(|idx| {
                                ConfigMapValue::Scalar(ConfigScalarValue::Int(
                                    i64::try_from(idx).unwrap_or(i64::MAX),
                                ))
                            })
                            .collect(),
                    ),
                };
            }
            if *json {
                serde_json::to_string(&val.to_json_value()).map_err(|e| e.to_string())
            } else {
                match val {
                    ConfigMapValue::Scalar(scalar) => Ok(scalar.describe()),
                    ConfigMapValue::Map(_) => Err(
                        "Complicated objects can be printed only with --json flag. Alternatively, you can try to inspect keys of the object with --keys flag"
                            .to_owned(),
                    ),
                    ConfigMapValue::Array(array) => {
                        let mut plain = Vec::with_capacity(array.len());
                        for elem in array {
                            match elem {
                                ConfigMapValue::Scalar(scalar) => plain.push(scalar.describe()),
                                ConfigMapValue::Map(_) | ConfigMapValue::Array(_) => {
                                    return Err(
                                        "Printing array of non-string objects is supported only with --json flag.Alternatively, you can try to inspect keys of the object with --keys flag"
                                            .to_owned(),
                                    );
                                }
                            }
                        }
                        plain.sort();
                        Ok(plain.join("\n"))
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigScalarValue {
    String(String),
    Int(i64),
}

impl ConfigScalarValue {
    fn describe(&self) -> String {
        match self {
            Self::String(s) => s.clone(),
            Self::Int(n) => n.to_string(),
        }
    }

    fn upstream_debug(&self) -> String {
        match self {
            Self::String(s) => format!("string({s:?})"),
            Self::Int(n) => format!("int({n})"),
        }
    }

    fn to_json_value(&self) -> serde_json::Value {
        match self {
            Self::String(s) => serde_json::Value::String(s.clone()),
            Self::Int(n) => serde_json::Value::Number((*n).into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigMapValue {
    Scalar(ConfigScalarValue),
    Map(BTreeMap<String, Self>),
    Array(Vec<Self>),
}

impl ConfigMapValue {
    fn find(&self, key_path: &[&str]) -> Result<&Self, String> {
        let Some((&head, tail)) = key_path.split_first() else {
            return Ok(self);
        };
        match self {
            Self::Scalar(scalar) => Err(format!(
                "Can't dereference scalar value '{}'",
                scalar.describe()
            )),
            Self::Map(map) => map
                .get(head)
                .ok_or_else(|| format!("No value at key token '{head}'"))?
                .find(tail),
            Self::Array(array) => {
                let idx = head
                    .parse::<isize>()
                    .map_err(|_| format!("Can't convert key token '{head}' to Int"))?;
                let child = usize::try_from(idx)
                    .ok()
                    .and_then(|u| array.get(u))
                    .ok_or_else(|| {
                        format!("Index out of bounds. Index: {idx}, Size: {}", array.len())
                    })?;
                child.find(tail)
            }
        }
    }

    fn dump_all_keys_recursive(&self, path: &str, result: &mut Vec<String>) {
        result.push(path.to_owned());
        match self {
            Self::Scalar(_) => {}
            Self::Map(map) => {
                for (key, value) in map {
                    let next = if path == "." {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    value.dump_all_keys_recursive(&next, result);
                }
            }
            Self::Array(array) => {
                for (idx, value) in array.iter().enumerate() {
                    let next = if path == "." {
                        idx.to_string()
                    } else {
                        format!("{path}.{idx}")
                    };
                    value.dump_all_keys_recursive(&next, result);
                }
            }
        }
    }

    fn to_json_value(&self) -> serde_json::Value {
        match self {
            Self::Scalar(s) => s.to_json_value(),
            Self::Map(map) => {
                let obj: serde_json::Map<String, serde_json::Value> = map
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_json_value()))
                    .collect();
                serde_json::Value::Object(obj)
            }
            Self::Array(array) => {
                serde_json::Value::Array(array.iter().map(Self::to_json_value).collect())
            }
        }
    }
}

fn parse_config_key_path(key: &str) -> Result<Vec<&str>, String> {
    if key == "." {
        return Ok(Vec::new());
    }
    if key.is_empty() {
        return Err("Invalid empty key".to_owned());
    }
    if key.contains("..") || key.ends_with('.') {
        return Err(format!("Invalid key '{key}'"));
    }
    Ok(key.split('.').collect())
}

fn build_config_map(config: &SynthesizedConfig) -> ConfigMapValue {
    let mut mode_entries = BTreeMap::new();
    for (mode_name, mode_cfg) in &config.modes {
        let mut binding_entries = BTreeMap::new();
        for binding in mode_cfg.bindings.values() {
            binding_entries.insert(
                binding.description_with_key_notation.clone(),
                ConfigMapValue::Scalar(ConfigScalarValue::String(
                    binding.commands_description.clone(),
                )),
            );
        }
        let mut single_mode = BTreeMap::new();
        single_mode.insert("binding".to_owned(), ConfigMapValue::Map(binding_entries));
        mode_entries.insert(mode_name.clone(), ConfigMapValue::Map(single_mode));
    }
    let mut root = BTreeMap::new();
    root.insert("mode".to_owned(), ConfigMapValue::Map(mode_entries));
    ConfigMapValue::Map(root)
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
    Ok(rendered.join("\n"))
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
    if let Some(ref want_app) = legacy.app_id
        && &win.app_id != want_app
    {
        return false;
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
    if let Some(want_startup) = legacy.during_aerospace_startup
        && ctx.during_startup != want_startup
    {
        return false;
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

fn validate_monitor_filters(world: &WorldState, filters: &[MonitorIdFilter]) -> Result<(), String> {
    let count = world.monitor_order().len();
    for &f in filters {
        if let MonitorIdFilter::Index(one_based) = f {
            let valid = one_based
                .checked_sub(1)
                .and_then(|v| usize::try_from(v).ok())
                .is_some_and(|idx| idx < count);
            if !valid {
                return Err(format!("Invalid monitor ID: {one_based}"));
            }
        }
    }
    Ok(())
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
    world.monitor_at_point(pt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_map_value_array_traversal_keys_json_and_errors() {
        let nested_map = ConfigMapValue::Map(BTreeMap::from([(
            "name".to_owned(),
            ConfigMapValue::Scalar(ConfigScalarValue::String("alpha".to_owned())),
        )]));
        let root = ConfigMapValue::Map(BTreeMap::from([(
            "items".to_owned(),
            ConfigMapValue::Array(vec![
                ConfigMapValue::Scalar(ConfigScalarValue::String("first".to_owned())),
                ConfigMapValue::Scalar(ConfigScalarValue::Int(42)),
                nested_map,
            ]),
        )]));

        // Valid index traversal (scalar, int, nested map field).
        assert_eq!(
            root.find(&["items", "0"]).ok(),
            Some(&ConfigMapValue::Scalar(ConfigScalarValue::String(
                "first".to_owned()
            )))
        );
        assert_eq!(
            root.find(&["items", "1"]).ok(),
            Some(&ConfigMapValue::Scalar(ConfigScalarValue::Int(42)))
        );
        assert_eq!(
            root.find(&["items", "2", "name"]).ok(),
            Some(&ConfigMapValue::Scalar(ConfigScalarValue::String(
                "alpha".to_owned()
            )))
        );

        // Non-integer index and out-of-bounds / negative indices fail with upstream messages.
        assert_eq!(
            root.find(&["items", "notAnInt"]),
            Err("Can't convert key token 'notAnInt' to Int".to_owned())
        );
        assert_eq!(
            root.find(&["items", "3"]),
            Err("Index out of bounds. Index: 3, Size: 3".to_owned())
        );
        assert_eq!(
            root.find(&["items", "-1"]),
            Err("Index out of bounds. Index: -1, Size: 3".to_owned())
        );

        // Recursive `--all-keys` dumps array indices in order.
        let mut dumped = Vec::new();
        root.dump_all_keys_recursive(".", &mut dumped);
        assert_eq!(
            dumped,
            vec![
                ".",
                "items",
                "items.0",
                "items.1",
                "items.2",
                "items.2.name"
            ]
        );

        // JSON encoding preserves string/int/object element types.
        assert_eq!(
            root.to_json_value(),
            serde_json::json!({ "items": ["first", 42, { "name": "alpha" }] })
        );
    }
}
