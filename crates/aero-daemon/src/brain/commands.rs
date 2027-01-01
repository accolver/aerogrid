//! Full command execution table for [`DaemonBrain`] covering all 45 upstream + 2 operational
//! commands (`TDD.md §5.1`, `§6.2`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use aero_cli_args::{
    CallbackKind, CardinalOrDfsArg, CmdArgs, DirectionArg, ExitCode, FocusBoundariesActionArg,
    FocusBoundariesArg, FocusTargetArg, GapsTargetArg, LayoutDescription, LogicalWorkspaceName,
    MonitorTargetArg, MouseTarget, MoveBoundariesActionArg, NextPrev, ParsedCmd,
    ResizeDimensionArg, ResizeUnitsArg, Shell, SplitArg, ToggleArg, VolumeAction, WorkspaceTarget,
    parse_shell_commands,
};
use aero_config::{ParseOptions, parse_config_str, resolve_monitor_description};
use aero_core::{
    CardinalDirection, FocusBoundaries, FocusBoundariesAction, FocusOptions, FocusTarget,
    GapsTarget, LayoutToggleTarget, Manageability, MonitorTarget, MoveBoundaries,
    MoveBoundariesAction, MoveOptions, Orientation, ResizeDimension, ResizeMode, SplitOrientation,
    SwapOptions, SwapTarget, ToggleMode, WindowId, WindowKey, WindowPlacement, WorkspaceKey,
};
use aero_platform::{BackendCapabilities, Point, VolumeOp};

use super::format_eval::{
    FormatContext, build_core_settings, eval_test_predicate, format_echo_args, run_config_query,
    run_list_apps, run_list_modes, run_list_monitors, run_list_windows, run_list_workspaces,
};
use super::{
    ActiveTransaction, CmdStepOutcome, DaemonBrain, PENDING_TRANSITION_TIMEOUT_US, PendingRpcKind,
};

#[derive(Debug, Clone, Copy)]
struct ResolvedLiveFocus {
    workspace: WorkspaceKey,
    window: Option<WindowKey>,
}

impl DaemonBrain {
    /// Executes one leaf [`CmdArgs`] inside an active Lane-2 `ShellTransaction`.
    pub(super) fn execute_single_cmd(
        &mut self,
        cmd: &CmdArgs,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        if (self.read_only_daemon || tx.is_read_only()) && !cmd.kind().is_allowed_in_read_only() {
            return CmdStepOutcome::Finished {
                exit_code: ExitCode::Error.as_i32(),
                stdout: String::new(),
                stderr: format!(
                    "Command '{}' is forbidden in --read-only mode",
                    cmd.kind().as_str()
                ),
            };
        }
        if !self.enabled
            && !cmd.kind().is_allowed_when_disabled()
            && !matches!(cmd, CmdArgs::ListModes { .. })
        {
            return CmdStepOutcome::Finished {
                exit_code: ExitCode::Error.as_i32(),
                stdout: String::new(),
                stderr: "AeroGrid is disabled".to_owned(),
            };
        }

        match cmd {
            // Focus can change the layout diff without renewing silent Wayland moves.
            // Gaps only invalidates unobserved moves inside `exec_gaps_cmd` when values change.
            CmdArgs::Focus { .. } | CmdArgs::FocusBackAndForth | CmdArgs::Gaps { .. } => {
                self.exec_tree_cmd(cmd, tx)
            }
            CmdArgs::FocusMonitor { .. } => self.exec_workspace_monitor_cmd(cmd, tx),

            CmdArgs::Move { .. }
            | CmdArgs::JoinWith { .. }
            | CmdArgs::Split { .. }
            | CmdArgs::Swap { .. }
            | CmdArgs::Layout { .. }
            | CmdArgs::Resize { .. }
            | CmdArgs::BalanceSizes { .. }
            | CmdArgs::FlattenWorkspaceTree { .. } => {
                self.invalidate_unobserved_moves();
                self.exec_tree_cmd(cmd, tx)
            }

            CmdArgs::Workspace { .. }
            | CmdArgs::WorkspaceBackAndForth
            | CmdArgs::SummonWorkspace { .. }
            | CmdArgs::MoveNodeToWorkspace { .. }
            | CmdArgs::MoveNodeToMonitor { .. }
            | CmdArgs::MoveWorkspaceToMonitor { .. } => {
                self.invalidate_unobserved_moves();
                self.exec_workspace_monitor_cmd(cmd, tx)
            }

            CmdArgs::Fullscreen { .. }
            | CmdArgs::Close { .. }
            | CmdArgs::CloseAllWindowsButCurrent { .. }
            | CmdArgs::MoveMouse { .. }
            | CmdArgs::MacosNativeFullscreen { .. }
            | CmdArgs::MacosNativeMinimize { .. }
            | CmdArgs::Volume { .. } => {
                if matches!(cmd, CmdArgs::Fullscreen { .. }) {
                    self.invalidate_unobserved_moves();
                }
                self.exec_window_input_cmd(cmd, tx)
            }

            CmdArgs::ListWindows { .. }
            | CmdArgs::ListWorkspaces { .. }
            | CmdArgs::ListMonitors { .. }
            | CmdArgs::ListApps { .. }
            | CmdArgs::ListModes { .. }
            | CmdArgs::ListExecEnvVars
            | CmdArgs::Config { .. }
            | CmdArgs::DebugWindows { .. } => self.exec_inspect_cmd(cmd, tx),

            CmdArgs::Mode { .. }
            | CmdArgs::Enable { .. }
            | CmdArgs::ReloadConfig { .. }
            | CmdArgs::Eval { .. }
            | CmdArgs::Test { .. }
            | CmdArgs::TestNot { .. }
            | CmdArgs::True
            | CmdArgs::False
            | CmdArgs::Echo { .. }
            | CmdArgs::RunCallback { .. }
            | CmdArgs::TriggerBinding { .. }
            | CmdArgs::ExecAndForget { .. }
            | CmdArgs::Subscribe { .. }
            | CmdArgs::RecoverWindows
            | CmdArgs::InstallBridge { .. } => self.exec_control_script_cmd(cmd, tx),
        }
    }

    /// Pure cached read-only execution path used both inside transactions and on the read-only bypass.
    pub(super) fn execute_pure_read_cmd(
        &self,
        cmd: &CmdArgs,
        read_only: bool,
    ) -> Result<String, String> {
        let ctx = FormatContext {
            world: &self.world,
            profile: self.profile,
            during_startup: self.during_startup,
        };
        match cmd {
            CmdArgs::ListWindows {
                monitors,
                focused,
                workspaces,
                pid,
                app_bundle_id,
                format,
                output_only_count,
                json,
            } => run_list_windows(
                &ctx,
                monitors,
                *focused,
                workspaces,
                *pid,
                app_bundle_id.as_deref(),
                format,
                *output_only_count,
                *json,
                self.last_pointer_pos,
            ),
            CmdArgs::ListWorkspaces {
                on_monitors,
                visible,
                empty,
                format,
                output_only_count,
                json,
            } => run_list_workspaces(
                &ctx,
                on_monitors,
                *visible,
                *empty,
                format,
                *output_only_count,
                *json,
                self.last_pointer_pos,
            ),
            CmdArgs::ListMonitors {
                focused,
                mouse,
                format,
                output_only_count,
                json,
            } => run_list_monitors(
                &ctx,
                *focused,
                *mouse,
                format,
                *output_only_count,
                *json,
                self.last_pointer_pos,
            ),
            CmdArgs::ListApps {
                macos_native_hidden,
                format,
                output_only_count,
                json,
            } => run_list_apps(
                &ctx,
                *macos_native_hidden,
                format,
                *output_only_count,
                *json,
            ),
            CmdArgs::ListModes {
                current,
                output_only_count,
                json,
            } => run_list_modes(
                &self.config,
                self.active_mode.as_deref(),
                *current,
                *output_only_count,
                *json,
            ),
            CmdArgs::Config { mode } => {
                run_config_query(&self.config, self.config_path.as_deref(), mode, read_only)
            }
            CmdArgs::True => Ok(String::new()),
            CmdArgs::False => Err(String::new()),
            _ => Err("Unsupported read bypass command".to_owned()),
        }
    }

    fn exec_tree_cmd(&mut self, cmd: &CmdArgs, tx: &ActiveTransaction) -> CmdStepOutcome {
        match cmd {
            CmdArgs::Focus {
                target,
                ignore_floating,
                boundaries,
                boundaries_action,
                fail_if_fullscreen,
                fail_if_macos_native_fullscreen,
            } => {
                if let Some(err) = self.check_focus_fullscreen_guards(
                    *fail_if_fullscreen,
                    *fail_if_macos_native_fullscreen,
                ) {
                    return fail_outcome(err);
                }
                self.exec_focus_cmd(*target, *ignore_floating, *boundaries, *boundaries_action)
            }
            CmdArgs::FocusBackAndForth => self.exec_focus_back_and_forth(),
            CmdArgs::Move {
                direction,
                window_id,
                boundaries,
                boundaries_action,
                fail_if_fullscreen,
                fail_if_macos_native_fullscreen,
            } => self.exec_move_cmd(
                *direction,
                *window_id,
                *boundaries,
                *boundaries_action,
                *fail_if_fullscreen,
                *fail_if_macos_native_fullscreen,
                tx,
            ),
            CmdArgs::JoinWith {
                direction,
                window_id,
            } => {
                let wk = match self.resolve_required_window(*window_id, tx) {
                    Ok(wk) => wk,
                    Err(err) => return fail_outcome(err),
                };
                result_bool_outcome(self.world.cmd_join_with_on(wk, map_dir(*direction)))
            }
            CmdArgs::Split { arg, window_id } => {
                let wk = match self.resolve_required_window(*window_id, tx) {
                    Ok(wk) => wk,
                    Err(err) => return fail_outcome(err),
                };
                let s = match arg {
                    SplitArg::Horizontal => SplitOrientation::Horizontal,
                    SplitArg::Vertical => SplitOrientation::Vertical,
                    SplitArg::Opposite => SplitOrientation::Opposite,
                };
                result_bool_outcome(self.world.cmd_split_on(wk, s))
            }
            CmdArgs::Swap {
                target,
                swap_focus,
                wrap_around,
                window_id,
            } => self.exec_swap_cmd(*target, *swap_focus, *wrap_around, *window_id, tx),
            CmdArgs::Layout {
                toggle_between,
                window_id,
                workspace,
                root,
                fail_if_noop,
                for_next_detected_window,
            } => self.exec_layout_cmd(
                toggle_between,
                *window_id,
                workspace.as_ref(),
                *root,
                *fail_if_noop,
                *for_next_detected_window,
                tx,
            ),
            CmdArgs::Resize {
                dimension,
                units,
                window_id,
            } => self.exec_resize_cmd(*dimension, *units, *window_id, tx),
            CmdArgs::Gaps { target, units } => self.exec_gaps_cmd(*target, *units),
            CmdArgs::BalanceSizes { workspace } => {
                let ws = self.resolve_workspace(workspace.as_ref(), tx);
                self.clear_all_clamped_windows();
                self.world.cmd_balance_sizes(ws);
                ok_outcome(String::new())
            }
            CmdArgs::FlattenWorkspaceTree { workspace } => {
                let ws = self.resolve_workspace(workspace.as_ref(), tx);
                self.clear_all_clamped_windows();
                let _ = self.world.cmd_flatten_workspace_tree(ws);
                ok_outcome(String::new())
            }
            _ => fail_outcome("Unreachable tree command"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_move_cmd(
        &mut self,
        direction: DirectionArg,
        window_id: Option<u64>,
        boundaries: FocusBoundariesArg,
        boundaries_action: MoveBoundariesActionArg,
        fail_if_fullscreen: bool,
        fail_if_macos_native_fullscreen: bool,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let wk = match self.resolve_required_window(window_id, tx) {
            Ok(wk) => wk,
            Err(err) => return fail_outcome(err),
        };
        if let Some(err) = self.check_window_fullscreen_guards(
            wk,
            fail_if_fullscreen,
            fail_if_macos_native_fullscreen,
        ) {
            return fail_outcome(err);
        }
        if self.profile == aero_config::TargetProfile::MacOs {
            let win = &self.world.windows()[wk];
            if let WindowPlacement::Floating { workspace } = win.placement() {
                let area = self.world.monitors()[self.world.workspaces()[workspace].monitor()]
                    .info
                    .work_area;
                let mut frame = win.floating_rect.unwrap_or(win.last_restore_rect);
                let old = frame;
                let shift = |pos: i32, delta: i32, min: i32, max: i32| {
                    pos.saturating_add(delta).clamp(min, max.max(min))
                };
                match direction {
                    DirectionArg::Left | DirectionArg::Right => {
                        frame.x = shift(
                            frame.x,
                            if direction == DirectionArg::Left {
                                -50
                            } else {
                                50
                            },
                            area.x,
                            area.right().saturating_sub(frame.width),
                        );
                    }
                    DirectionArg::Up | DirectionArg::Down => {
                        frame.y = shift(
                            frame.y,
                            if direction == DirectionArg::Up {
                                -50
                            } else {
                                50
                            },
                            area.y,
                            area.bottom().saturating_sub(frame.height),
                        );
                    }
                }
                if old == frame && boundaries_action == MoveBoundariesActionArg::Fail {
                    return fail_outcome("Reached the workspace edge");
                }
                self.world.set_window_floating_rect(wk, frame);
                return ok_outcome(String::new());
            }
        }
        let opts = MoveOptions {
            boundaries: match boundaries {
                FocusBoundariesArg::Workspace => MoveBoundaries::Workspace,
                FocusBoundariesArg::AllMonitorsOuterFrame => MoveBoundaries::AllMonitorsOuterFrame,
            },
            boundaries_action: match boundaries_action {
                MoveBoundariesActionArg::Stop => MoveBoundariesAction::Stop,
                MoveBoundariesActionArg::Fail => MoveBoundariesAction::Fail,
                MoveBoundariesActionArg::CreateImplicitContainer => {
                    MoveBoundariesAction::CreateImplicitContainer
                }
            },
        };
        result_bool_outcome(self.world.cmd_move_on(wk, map_dir(direction), opts))
    }

    fn exec_swap_cmd(
        &mut self,
        target: CardinalOrDfsArg,
        swap_focus: bool,
        wrap_around: bool,
        window_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let wk = match self.resolve_required_window(window_id, tx) {
            Ok(wk) => wk,
            Err(err) => return fail_outcome(err),
        };
        let st = match target {
            CardinalOrDfsArg::Direction(d) => SwapTarget::Direction(map_dir(d)),
            CardinalOrDfsArg::Dfs(aero_cli_args::DfsNextPrev::DfsNext) => SwapTarget::DfsNext,
            CardinalOrDfsArg::Dfs(aero_cli_args::DfsNextPrev::DfsPrev) => SwapTarget::DfsPrev,
        };
        let opts = SwapOptions {
            wrap_around,
            swap_focus,
        };
        result_bool_outcome(self.world.cmd_swap_on(wk, st, opts))
    }

    fn exec_focus_back_and_forth(&mut self) -> CmdStepOutcome {
        let Some((prev_ws_name, prev_wid)) = self.prev_live_focus.clone() else {
            return fail_outcome("Prev window has been closed");
        };
        let cur_gf = self.world.global_focus();
        let cur_ws_name = self.world.workspaces()[cur_gf.workspace].name.clone();
        let cur_wid = cur_gf.window.map(|wk| self.world.windows()[wk].id);

        // Resolve frozen focus identically to upstream `FrozenFocus.live` (`focus.swift:39-49`).
        let existing_ws = self.world.workspace_by_name().get(&prev_ws_name).copied();
        let resolved_win = prev_wid.and_then(|wid| {
            let wk = self.world.window_by_id(wid)?;
            let win_ws = self.world.window_workspace(wk)?;
            (Some(win_ws) == existing_ws && self.world.windows()[wk].is_focusable_inhabited())
                .then_some(wk)
        });

        if let Some(wk) = resolved_win {
            if cur_gf.window == Some(wk) {
                return fail_outcome("Prev window has been closed");
            }
            if self.world.focus_window(wk, false) {
                return ok_outcome(String::new());
            }
            return fail_outcome("Previously focused window is no longer focusable");
        }

        // Fall back to focusing the previous workspace (including empty workspaces).
        let fallback_wid = existing_ws
            .and_then(|ws| self.world.most_recent_focusable_window(ws))
            .map(|wk| self.world.windows()[wk].id);
        if prev_ws_name == cur_ws_name && fallback_wid == cur_wid {
            return fail_outcome("Prev window has been closed");
        }
        let _ = self.world.cmd_workspace(&prev_ws_name);
        ok_outcome(String::new())
    }

    fn check_focus_fullscreen_guards(
        &self,
        fail_if_fullscreen: bool,
        fail_if_macos_native_fullscreen: bool,
    ) -> Option<&'static str> {
        let wk = self.world.global_focus().window?;
        self.check_window_fullscreen_guards(wk, fail_if_fullscreen, fail_if_macos_native_fullscreen)
    }

    fn check_window_fullscreen_guards(
        &self,
        wk: WindowKey,
        fail_if_fullscreen: bool,
        fail_if_macos_native_fullscreen: bool,
    ) -> Option<&'static str> {
        let win = self.world.windows().get(wk)?;
        if fail_if_fullscreen && win.is_fullscreen {
            return Some("Target window is fullscreen");
        }
        if fail_if_macos_native_fullscreen
            && matches!(win.placement(), WindowPlacement::NativeFullscreen { .. })
        {
            return Some("Target window is in native fullscreen");
        }
        None
    }

    fn exec_focus_cmd(
        &mut self,
        target: FocusTargetArg,
        ignore_floating: bool,
        boundaries: FocusBoundariesArg,
        boundaries_action: FocusBoundariesActionArg,
    ) -> CmdStepOutcome {
        let ft = match target {
            FocusTargetArg::Direction(d) => FocusTarget::Direction(map_dir(d)),
            FocusTargetArg::DfsRelative(aero_cli_args::DfsNextPrev::DfsNext) => {
                FocusTarget::DfsNext
            }
            FocusTargetArg::DfsRelative(aero_cli_args::DfsNextPrev::DfsPrev) => {
                FocusTarget::DfsPrev
            }
            FocusTargetArg::DfsIndex(i) => FocusTarget::DfsIndex(i as usize),
            FocusTargetArg::WindowId(id) => FocusTarget::WindowId(WindowId(id)),
        };
        let opts = FocusOptions {
            ignore_floating,
            boundaries: match boundaries {
                FocusBoundariesArg::Workspace => FocusBoundaries::Workspace,
                FocusBoundariesArg::AllMonitorsOuterFrame => FocusBoundaries::AllMonitorsOuterFrame,
            },
            boundaries_action: match boundaries_action {
                FocusBoundariesActionArg::Stop => FocusBoundariesAction::Stop,
                FocusBoundariesActionArg::Fail => FocusBoundariesAction::Fail,
                FocusBoundariesActionArg::WrapAroundTheWorkspace => {
                    FocusBoundariesAction::WrapAroundTheWorkspace
                }
                FocusBoundariesActionArg::WrapAroundAllMonitors => {
                    FocusBoundariesAction::WrapAroundAllMonitors
                }
            },
        };
        result_bool_outcome(self.world.cmd_focus(ft, opts))
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_layout_cmd(
        &mut self,
        toggle_between: &[LayoutDescription],
        window_id: Option<u64>,
        workspace: Option<&LogicalWorkspaceName>,
        root: bool,
        fail_if_noop: bool,
        for_next_detected_window: bool,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        if for_next_detected_window {
            self.next_window_layout_override = toggle_between.first().copied();
            return ok_outcome(String::new());
        }
        let resolved = match self.resolve_live_focus(window_id, workspace, tx) {
            Ok(r) => r,
            Err(err) => return fail_outcome(err),
        };
        let target_ws = resolved.workspace;
        let target_win = if root { None } else { resolved.window };

        self.clear_all_clamped_windows();
        let detaching = target_win.filter(|&wk| {
            self.profile == aero_config::TargetProfile::MacOs
                && matches!(
                    self.world.windows()[wk].placement(),
                    WindowPlacement::Tiling { .. }
                )
        });
        let first_float =
            detaching.is_some_and(|wk| self.world.windows()[wk].floating_rect.is_none());
        let mapped = map_layout_targets(toggle_between);
        let res = self
            .world
            .cmd_layout_on(target_ws, target_win, root, &mapped);
        if let Some(wk) = target_win
            && self.world.windows().contains_key(wk)
            && matches!(
                self.world.windows()[wk].placement(),
                WindowPlacement::Floating { .. }
            )
        {
            if detaching.is_some() {
                let _ = self.world.cmd_fullscreen_on(wk, ToggleMode::Off, false);
                if first_float {
                    let area = self.world.monitors()[self.world.workspaces()[target_ws].monitor()]
                        .info
                        .work_area;
                    if let Some(mut frame) = self.world.windows()[wk].floating_rect {
                        // Leave a draggable margin on axes previously filled by the tile.
                        let adjust = |pos: &mut i32, size: &mut i32, span: i32| {
                            let limit = (span - span / 5).max(1);
                            if *size > limit {
                                *pos = pos.saturating_add((*size - limit) / 2);
                                *size = limit;
                            }
                        };
                        adjust(&mut frame.x, &mut frame.width, area.width);
                        adjust(&mut frame.y, &mut frame.height, area.height);
                        self.world.set_window_floating_rect(wk, frame);
                    }
                }
            }
            if let Some(h) = self.world.windows()[wk].platform_handle() {
                self.geometry_fsm.on_transition_to_floating(h);
            }
        }
        match res {
            Ok(false) if fail_if_noop => fail_outcome("Already in the requested layout mode"),
            Ok(true | false) => ok_outcome(String::new()),
            Err(err) => fail_outcome(err.to_string()),
        }
    }

    fn exec_resize_cmd(
        &mut self,
        dimension: ResizeDimensionArg,
        units: ResizeUnitsArg,
        window_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let wk = match self.resolve_required_window(window_id, tx) {
            Ok(wk) => wk,
            Err(err) => return fail_outcome(err),
        };
        let dim = match dimension {
            ResizeDimensionArg::Width => ResizeDimension::Width,
            ResizeDimensionArg::Height => ResizeDimension::Height,
            ResizeDimensionArg::Smart => ResizeDimension::Smart,
            ResizeDimensionArg::SmartOpposite => ResizeDimension::SmartOpposite,
        };
        let mode = match units {
            ResizeUnitsArg::Set(n) => ResizeMode::Set(i32::try_from(n).unwrap_or(i32::MAX)),
            ResizeUnitsArg::Add(n) => ResizeMode::Add(i32::try_from(n).unwrap_or(i32::MAX)),
            ResizeUnitsArg::Subtract(n) => ResizeMode::Sub(i32::try_from(n).unwrap_or(i32::MAX)),
        };
        result_bool_outcome(self.world.cmd_resize_on(wk, dim, mode))
    }

    fn exec_gaps_cmd(&mut self, target: GapsTargetArg, units: ResizeUnitsArg) -> CmdStepOutcome {
        let core_target = match target {
            GapsTargetArg::All => GapsTarget::All,
            GapsTargetArg::Inner => GapsTarget::Inner,
            GapsTargetArg::InnerHorizontal => GapsTarget::InnerHorizontal,
            GapsTargetArg::InnerVertical => GapsTarget::InnerVertical,
            GapsTargetArg::Outer => GapsTarget::Outer,
        };
        let mode = match units {
            ResizeUnitsArg::Set(n) => ResizeMode::Set(i32::try_from(n).unwrap_or(i32::MAX)),
            ResizeUnitsArg::Add(n) => ResizeMode::Add(i32::try_from(n).unwrap_or(i32::MAX)),
            ResizeUnitsArg::Subtract(n) => ResizeMode::Sub(i32::try_from(n).unwrap_or(i32::MAX)),
        };
        if self.world.cmd_gaps(core_target, mode) {
            self.invalidate_unobserved_moves();
            self.runtime_gaps.record(core_target, mode);
            let affected = self.world.visible_affected_tile_handles(core_target);
            let cleared = self.geometry_fsm.clear_clamped_for_handles(&affected);
            for h in cleared {
                if let Some(wk) = self.world.window_by_handle(h) {
                    self.world
                        .set_window_manageability(wk, Manageability::Managed);
                }
            }
            for h in affected {
                let _ = self.last_dispatched_rects.remove(&h);
            }
        }
        ok_outcome(String::new())
    }

    fn exec_workspace_monitor_cmd(
        &mut self,
        cmd: &CmdArgs,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        match cmd {
            CmdArgs::Workspace {
                target,
                auto_back_and_forth,
                wrap_around,
                fail_if_noop,
                explicit_stdin,
            } => self.exec_workspace_switch(
                target,
                *auto_back_and_forth,
                *wrap_around,
                *fail_if_noop,
                *explicit_stdin,
                tx,
            ),
            CmdArgs::WorkspaceBackAndForth => match self.world.cmd_workspace_back_and_forth() {
                Ok(_) => ok_outcome(String::new()),
                Err(err) => fail_outcome(err.to_string()),
            },
            CmdArgs::SummonWorkspace {
                target,
                fail_if_noop,
            } => {
                let cur_ws = self.world.global_focus().workspace;
                if *fail_if_noop && &self.world.workspaces()[cur_ws].name == target {
                    return fail_outcome("Workspace is already focused on current monitor");
                }
                match self.world.cmd_summon_workspace(target) {
                    Ok(_) => ok_outcome(String::new()),
                    Err(err) => fail_outcome(err.to_string()),
                }
            }
            CmdArgs::MoveNodeToWorkspace {
                target,
                wrap_around,
                fail_if_noop,
                window_id,
                focus_follows_window,
                explicit_stdin,
            } => self.exec_move_node_to_workspace(
                target,
                *wrap_around,
                *fail_if_noop,
                *window_id,
                *focus_follows_window,
                *explicit_stdin,
                tx,
            ),
            CmdArgs::FocusMonitor {
                target,
                wrap_around,
            } => match self.resolve_monitor_target(target, *wrap_around) {
                Ok(mt) => match self.world.cmd_focus_monitor(mt) {
                    Ok(_) => ok_outcome(String::new()),
                    Err(err) => fail_outcome(err.to_string()),
                },
                Err(err) => fail_outcome(err),
            },
            CmdArgs::MoveNodeToMonitor {
                target,
                wrap_around,
                window_id,
                focus_follows_window,
                fail_if_noop,
            } => self.exec_move_node_to_monitor(
                target,
                *wrap_around,
                *window_id,
                *focus_follows_window,
                *fail_if_noop,
                tx,
            ),
            CmdArgs::MoveWorkspaceToMonitor {
                target,
                wrap_around,
                workspace,
            } => {
                let target_ws = match self.resolve_live_focus(None, workspace.as_ref(), tx) {
                    Ok(r) => r.workspace,
                    Err(err) => return fail_outcome(err),
                };
                match self.resolve_monitor_target(target, *wrap_around) {
                    Ok(mt) => match self.world.cmd_move_workspace_to_monitor_on(target_ws, mt) {
                        Ok(_) => ok_outcome(String::new()),
                        Err(err) => fail_outcome(err.to_string()),
                    },
                    Err(err) => fail_outcome(err),
                }
            }
            _ => fail_outcome("Unreachable workspace/monitor command"),
        }
    }

    fn exec_workspace_switch(
        &mut self,
        target: &WorkspaceTarget,
        auto_back_and_forth: bool,
        wrap_around: bool,
        fail_if_noop: bool,
        explicit_stdin: Option<bool>,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let cur_ws = self.world.global_focus().workspace;
        let name = match self.resolve_workspace_target(
            cur_ws,
            target,
            wrap_around,
            explicit_stdin,
            &tx.pipe_input,
        ) {
            Ok(name) => name,
            Err(err) => return fail_outcome(err),
        };
        if self.world.workspaces()[cur_ws].name == name {
            if auto_back_and_forth && matches!(target, WorkspaceTarget::Direct(_)) {
                return match self.world.cmd_workspace_back_and_forth() {
                    Ok(_) => ok_outcome(String::new()),
                    Err(err) => fail_outcome(err.to_string()),
                };
            }
            if fail_if_noop {
                return fail_outcome("Already on target workspace");
            }
            return ok_outcome(String::new());
        }
        let _ = self.world.cmd_workspace(&name);
        ok_outcome(String::new())
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_move_node_to_workspace(
        &mut self,
        target: &WorkspaceTarget,
        wrap_around: bool,
        fail_if_noop: bool,
        window_id: Option<u64>,
        focus_follows_window: bool,
        explicit_stdin: Option<bool>,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let wk = match self.resolve_required_window_allow_unparented(window_id, tx) {
            Ok(wk) => wk,
            Err(err) => return fail_outcome(err),
        };
        let subject_ws = match self.world.window_workspace(wk) {
            Some(ws) => ws,
            None if target.is_relative() => {
                return fail_outcome("Target window doesn't belong to any workspace");
            }
            None => self.world.global_focus().workspace,
        };
        let name = match self.resolve_workspace_target(
            subject_ws,
            target,
            wrap_around,
            explicit_stdin,
            &tx.pipe_input,
        ) {
            Ok(name) => name,
            Err(err) => return fail_outcome(err),
        };
        match self
            .world
            .cmd_move_node_to_workspace_on(wk, &name, focus_follows_window, None)
        {
            Ok((_, false)) if fail_if_noop => fail_outcome("Window is already on target workspace"),
            Ok(_) => ok_outcome(String::new()),
            Err(err) => fail_outcome(err.to_string()),
        }
    }

    fn exec_move_node_to_monitor(
        &mut self,
        target: &MonitorTargetArg,
        wrap_around: bool,
        window_id: Option<u64>,
        focus_follows_window: bool,
        fail_if_noop: bool,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let wk = match self.resolve_required_window(window_id, tx) {
            Ok(wk) => wk,
            Err(err) => return fail_outcome(err),
        };
        let Some(cur_ws) = self.world.window_workspace(wk) else {
            return fail_outcome("Target window is not part of tree");
        };
        let cur_mk = self.world.workspaces()[cur_ws].monitor();
        let mt = match self.resolve_monitor_target(target, wrap_around) {
            Ok(mt) => mt,
            Err(err) => return fail_outcome(err),
        };
        let Some(target_mk) = self.resolve_monitor_key_from(cur_mk, mt) else {
            return fail_outcome("Target monitor not found");
        };
        let target_ws = self.world.monitors()[target_mk].visible_workspace();
        let target_ws_name = self.world.workspaces()[target_ws].name.clone();
        let target_root = self.world.workspaces()[target_ws].root_tiling();
        let insert_index = match target {
            MonitorTargetArg::Direction(d) => {
                let dir = map_dir(*d);
                (dir.is_positive()
                    && self.world.containers()[target_root].orientation == dir.orientation())
                .then_some(0)
            }
            _ => None,
        };
        match self.world.cmd_move_node_to_workspace_on(
            wk,
            &target_ws_name,
            focus_follows_window,
            insert_index,
        ) {
            Ok((_, false)) if fail_if_noop => fail_outcome("Window is already on target monitor"),
            Ok(_) => ok_outcome(String::new()),
            Err(err) => fail_outcome(err.to_string()),
        }
    }

    fn exec_window_input_cmd(&mut self, cmd: &CmdArgs, tx: &ActiveTransaction) -> CmdStepOutcome {
        match cmd {
            CmdArgs::Fullscreen {
                toggle,
                no_outer_gaps,
                fail_if_noop,
                window_id,
            } => {
                let wk = match self.resolve_required_window(*window_id, tx) {
                    Ok(wk) => wk,
                    Err(err) => return fail_outcome(err),
                };
                let mode = match toggle {
                    ToggleArg::On => ToggleMode::On,
                    ToggleArg::Off => ToggleMode::Off,
                    ToggleArg::Toggle => ToggleMode::Toggle,
                };
                match self.world.cmd_fullscreen_on(wk, mode, *no_outer_gaps) {
                    Ok(false) if *fail_if_noop => fail_outcome("Fullscreen state unchanged"),
                    Ok(true | false) => ok_outcome(String::new()),
                    Err(err) => fail_outcome(err.to_string()),
                }
            }
            CmdArgs::Close {
                quit_if_last_window,
                window_id,
            } => self.exec_close_cmd(*quit_if_last_window, *window_id, tx),
            CmdArgs::CloseAllWindowsButCurrent {
                quit_if_last_window,
            } => self.exec_close_all_but_current(*quit_if_last_window, tx),
            CmdArgs::MoveMouse {
                target,
                fail_if_noop,
            } => self.exec_move_mouse_cmd(*target, *fail_if_noop),
            CmdArgs::MacosNativeFullscreen {
                toggle,
                fail_if_noop,
                window_id,
            } => self.exec_macos_native_fullscreen(*toggle, *fail_if_noop, *window_id, tx),
            CmdArgs::MacosNativeMinimize { window_id } => {
                self.exec_macos_native_minimize(*window_id, tx)
            }
            CmdArgs::Volume { action, gui } => self.exec_volume_cmd(*action, *gui),
            _ => fail_outcome("Unreachable window/input command"),
        }
    }

    fn exec_macos_native_fullscreen(
        &mut self,
        toggle: ToggleArg,
        fail_if_noop: bool,
        window_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        if !self
            .backend
            .capabilities()
            .contains(BackendCapabilities::NATIVE_FULLSCREEN)
        {
            return fail_outcome("Platform backend does not support NATIVE_FULLSCREEN");
        }
        let wk = match self.resolve_required_window(window_id, tx) {
            Ok(wk) => wk,
            Err(err) => return fail_outcome(err),
        };
        let win = &self.world.windows()[wk];
        if win.is_pending_close() {
            return fail_outcome("Target window is pending close");
        }
        let Some(handle) = win.platform_handle() else {
            return fail_outcome("Target window has no platform handle");
        };
        let pid = win.pid;
        let desired = match toggle {
            ToggleArg::On => Some(true),
            ToggleArg::Off => Some(false),
            ToggleArg::Toggle => None,
        };
        let op = aero_platform::NativeWindowStateOp::SetFullscreen(desired);
        // Flush any pending workspace unhide/reposition plan strictly BEFORE marking the window
        // pending-native or dispatching `AXFullScreen` so chained commands like
        // `workspace 2; macos-native-fullscreen on` unhide the window first (`H1`).
        self.emit_layout_plan();
        self.world.mark_pending_native_fullscreen(
            wk,
            self.now.saturating_add_us(PENDING_TRANSITION_TIMEOUT_US),
        );
        let token = self.alloc_cmd_token();
        self.dispatch_or_defer_native_window_state(token, handle, op);
        CmdStepOutcome::Suspend {
            token,
            kind: PendingRpcKind::SetNativeWindowState {
                window_key: wk,
                handle,
                op,
                fail_if_noop,
            },
            pid_hint: Some(pid),
        }
    }

    fn exec_macos_native_minimize(
        &mut self,
        window_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        if !self
            .backend
            .capabilities()
            .contains(BackendCapabilities::NATIVE_MINIMIZE)
        {
            return fail_outcome("Platform backend does not support NATIVE_MINIMIZE");
        }
        let wk = match self.resolve_required_window(window_id, tx) {
            Ok(wk) => wk,
            Err(err) => return fail_outcome(err),
        };
        let win = &self.world.windows()[wk];
        if win.is_pending_close() {
            return fail_outcome("Target window is pending close");
        }
        let Some(handle) = win.platform_handle() else {
            return fail_outcome("Target window has no platform handle");
        };
        let pid = win.pid;
        let op = aero_platform::NativeWindowStateOp::Minimize;
        // Flush any pending workspace unhide/reposition plan strictly BEFORE marking the window
        // pending-native or dispatching `AXMinimized` (`H1`).
        self.emit_layout_plan();
        self.world.mark_pending_native_minimize(
            wk,
            self.now.saturating_add_us(PENDING_TRANSITION_TIMEOUT_US),
        );
        let token = self.alloc_cmd_token();
        self.dispatch_or_defer_native_window_state(token, handle, op);
        CmdStepOutcome::Suspend {
            token,
            kind: PendingRpcKind::SetNativeWindowState {
                window_key: wk,
                handle,
                op,
                fail_if_noop: false,
            },
            pid_hint: Some(pid),
        }
    }

    fn exec_close_cmd(
        &mut self,
        quit_if_last_window: bool,
        window_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let wk = match self.resolve_required_window_allow_unparented(window_id, tx) {
            Ok(wk) => wk,
            Err(err) => return fail_outcome(err),
        };
        let win = &self.world.windows()[wk];
        let pid = win.pid;
        let Some(handle) = win.platform_handle() else {
            return fail_outcome("Target window has no platform handle");
        };
        self.world.mark_pending_close(
            wk,
            self.now.saturating_add_us(PENDING_TRANSITION_TIMEOUT_US),
        );
        let token = self.alloc_cmd_token();
        self.backend.close_with_lifetime(
            token,
            handle,
            quit_if_last_window,
            self.x11_lifetimes.get(&handle).copied(),
        );
        CmdStepOutcome::Suspend {
            token,
            kind: PendingRpcKind::CloseWindow { window_key: wk },
            pid_hint: Some(pid),
        }
    }

    fn exec_close_all_but_current(
        &mut self,
        quit_if_last_window: bool,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let resolved = match self.resolve_live_focus(None, None, tx) {
            Ok(r) => r,
            Err(err) => return fail_outcome(err),
        };
        let Some(keep) = resolved.window else {
            return fail_outcome("Empty workspace");
        };
        let ws = resolved.workspace;
        let targets: Vec<(WindowKey, aero_platform::PlatformWindowHandle)> = self
            .world
            .windows()
            .iter()
            .filter(|&(wk, w)| {
                wk != keep
                    && w.is_focusable_inhabited()
                    && self.world.window_workspace(wk) == Some(ws)
            })
            .filter_map(|(wk, w)| w.platform_handle().map(|h| (wk, h)))
            .collect();
        if targets.is_empty() {
            return ok_outcome(String::new());
        }
        let sentinel = self.alloc_cmd_token();
        let mut remaining = BTreeMap::new();
        for (wk, handle) in targets {
            self.world.mark_pending_close(
                wk,
                self.now.saturating_add_us(PENDING_TRANSITION_TIMEOUT_US),
            );
            let tok = self.alloc_cmd_token();
            remaining.insert(tok, wk);
            self.backend.close_with_lifetime(
                tok,
                handle,
                quit_if_last_window,
                self.x11_lifetimes.get(&handle).copied(),
            );
        }
        CmdStepOutcome::Suspend {
            token: sentinel,
            kind: PendingRpcKind::CloseBatch {
                remaining,
                any_failed: false,
            },
            pid_hint: None,
        }
    }

    fn exec_move_mouse_cmd(&mut self, target: MouseTarget, fail_if_noop: bool) -> CmdStepOutcome {
        if !self
            .backend
            .capabilities()
            .contains(BackendCapabilities::POINTER_WARP)
        {
            return fail_outcome("Platform backend does not support POINTER_WARP");
        }
        let needs_query = matches!(
            target,
            MouseTarget::MonitorLazyCenter | MouseTarget::WindowLazyCenter
        );
        let gnome_origin = self.gnome_pointer_origin();
        if self.async_gnome() && gnome_origin.is_none() {
            return fail_outcome("GNOME pointer move requires a ready session");
        }
        if needs_query && (self.async_gnome() || self.last_pointer_pos.is_none()) {
            if !self
                .backend
                .capabilities()
                .contains(BackendCapabilities::POINTER_QUERY)
            {
                return fail_outcome("Platform backend does not support POINTER_QUERY");
            }
            let token = self.alloc_cmd_token();
            if !self.async_gnome() {
                self.backend.query_pointer_position_async(token);
            }
            return CmdStepOutcome::Suspend {
                token,
                kind: PendingRpcKind::QueryPointerForMoveMouse {
                    target,
                    fail_if_noop,
                    gnome_origin,
                },
                pid_hint: None,
            };
        }
        let (code, err) =
            self.apply_move_mouse_with_pointer(target, fail_if_noop, self.last_pointer_pos);
        CmdStepOutcome::Finished {
            exit_code: code,
            stdout: String::new(),
            stderr: err,
        }
    }

    fn exec_volume_cmd(&mut self, action: VolumeAction, gui: bool) -> CmdStepOutcome {
        if !self
            .backend
            .capabilities()
            .contains(BackendCapabilities::VOLUME_CONTROL)
        {
            return fail_outcome("Platform backend does not support VOLUME_CONTROL");
        }
        let op = match action {
            VolumeAction::Up => VolumeOp::Up {
                step_bps: VolumeOp::STANDARD_STEP_BPS,
                show_gui: gui,
            },
            VolumeAction::Down => VolumeOp::Down {
                step_bps: VolumeOp::STANDARD_STEP_BPS,
                show_gui: gui,
            },
            VolumeAction::Set(percent) => VolumeOp::Set {
                percent,
                show_gui: gui,
            },
            VolumeAction::MuteOn => VolumeOp::Mute { show_gui: gui },
            VolumeAction::MuteOff => VolumeOp::Unmute { show_gui: gui },
            VolumeAction::MuteToggle => VolumeOp::MuteToggle { show_gui: gui },
        };
        let token = self.alloc_cmd_token();
        self.backend.adjust_volume_async(token, op);
        CmdStepOutcome::Suspend {
            token,
            kind: PendingRpcKind::Volume,
            pid_hint: None,
        }
    }

    fn exec_inspect_cmd(&mut self, cmd: &CmdArgs, tx: &ActiveTransaction) -> CmdStepOutcome {
        match cmd {
            CmdArgs::ListExecEnvVars => {
                let mut lines: Vec<String> = self
                    .config
                    .exec
                    .resolved_env
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                lines.sort();
                ok_outcome(lines.join("\n"))
            }
            CmdArgs::DebugWindows { window_id } => {
                // Private L5 capture must work even with no focus or a wedged bridge.
                if window_id.is_none()
                    && self.async_gnome()
                    && let Some(snapshot) = self.coordinator.gnome_wal_timings()
                {
                    return ok_outcome(snapshot);
                }
                let wk = match self.resolve_optional_window(*window_id, tx) {
                    Ok(Some(wk)) => wk,
                    Ok(None) => {
                        let mut out = String::new();
                        if !self.unmanageable_handles.is_empty() {
                            let _ = write!(
                                out,
                                "unmanageable_handles: {:?}",
                                self.unmanageable_handles
                            );
                        }
                        return ok_outcome(out);
                    }
                    Err(err) => return fail_outcome(err),
                };
                let win = &self.world.windows()[wk];
                let pid = win.pid;
                let Some(handle) = win.platform_handle() else {
                    return fail_outcome("Target window has no platform handle");
                };
                let token = self.alloc_cmd_token();
                self.backend.dump_window_debug_info_async(token, handle);
                CmdStepOutcome::Suspend {
                    token,
                    kind: PendingRpcKind::DebugWindow { handle },
                    pid_hint: Some(pid),
                }
            }
            _ => match self.execute_pure_read_cmd(cmd, tx.is_read_only()) {
                Ok(stdout) => ok_outcome(stdout),
                Err(stderr) => fail_outcome(stderr),
            },
        }
    }

    fn exec_control_script_cmd(&mut self, cmd: &CmdArgs, tx: &ActiveTransaction) -> CmdStepOutcome {
        match cmd {
            CmdArgs::True => ok_outcome(String::new()),
            CmdArgs::ExecAndForget { command_line } => {
                if self.read_only_daemon || tx.is_read_only() {
                    return fail_outcome(
                        "Command 'exec-and-forget' is forbidden in --read-only mode",
                    );
                }
                if self.config.exec.shell.first().is_none_or(String::is_empty) {
                    return fail_outcome("Cannot run exec-and-forget: [exec].shell is empty");
                }
                self.enqueue_exec_job(crate::exec::PendingExecJob::ShellScript {
                    shell: self.config.exec.shell.clone(),
                    script: command_line.clone(),
                    env: self.config.exec.resolved_env.clone(),
                });
                ok_outcome(String::new())
            }
            CmdArgs::False => CmdStepOutcome::Finished {
                exit_code: ExitCode::False.as_i32(),
                stdout: String::new(),
                stderr: String::new(),
            },
            CmdArgs::Echo {
                is_stderr,
                window_id,
                args,
            } => self.exec_echo_cmd(*is_stderr, *window_id, args, tx),
            CmdArgs::Test { lhs, op, rhs } | CmdArgs::TestNot { lhs, op, rhs } => self
                .exec_test_cmd(
                    cmd,
                    *lhs,
                    *op,
                    rhs,
                    matches!(cmd, CmdArgs::TestNot { .. }),
                    tx,
                ),
            CmdArgs::Mode { target_mode } => self.exec_mode_cmd(target_mode),
            CmdArgs::Enable {
                target_state,
                fail_if_noop,
            } => self.exec_enable_cmd(*target_state, *fail_if_noop),
            CmdArgs::ReloadConfig {
                dry_run,
                warnings_as_errors,
                ..
            } => self.exec_reload_config(*dry_run, *warnings_as_errors),
            CmdArgs::Eval {
                use_stdin,
                shell_expr,
            } => match parse_shell_commands(shell_expr, false, false) {
                ParsedCmd::Cmd(sub_shell) => CmdStepOutcome::PushShell {
                    shell: sub_shell,
                    anchor_window: None,
                    anchor_workspace: None,
                    preserve_stdin: *use_stdin,
                    increment_depth: true,
                },
                ParsedCmd::Help(_) => fail_outcome("--help is not supported inside eval command"),
                ParsedCmd::Failure { msg, .. } => fail_outcome(msg),
            },
            CmdArgs::TriggerBinding { mode, binding } => {
                let Some(mode_cfg) = self.config.modes.get(mode) else {
                    return fail_outcome(format!("Unknown mode '{mode}'"));
                };
                let Some(found) = mode_cfg
                    .bindings
                    .values()
                    .find(|b| b.description_with_key_notation == *binding)
                    .or_else(|| mode_cfg.bindings.get(binding))
                else {
                    return fail_outcome(format!("Unknown binding '{binding}' in mode '{mode}'"));
                };
                CmdStepOutcome::PushShell {
                    shell: found.commands.clone(),
                    anchor_window: None,
                    anchor_workspace: None,
                    preserve_stdin: true,
                    increment_depth: true,
                }
            }
            CmdArgs::RunCallback {
                callback,
                for_every_window,
                window_id,
            } => self.exec_run_callback_cmd(*callback, *for_every_window, *window_id, tx),
            CmdArgs::Subscribe { .. } | CmdArgs::RecoverWindows | CmdArgs::InstallBridge { .. } => {
                fail_outcome(format!(
                    "'{}' is handled at the transport/CLI layer",
                    cmd.kind().as_str()
                ))
            }
            _ => fail_outcome("Unreachable control/script command"),
        }
    }

    fn exec_echo_cmd(
        &self,
        is_stderr: bool,
        window_id: Option<u64>,
        args: &[Vec<aero_cli_args::InterToken<aero_cli_args::InterVar>>],
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let resolved = match self.resolve_live_focus(window_id, None, tx) {
            Ok(r) => r,
            Err(err) => return fail_outcome(err),
        };
        let wk = resolved.window;
        let ws = resolved.workspace;
        let ctx = FormatContext {
            world: &self.world,
            profile: self.profile,
            during_startup: self.during_startup,
        };
        match format_echo_args(&ctx, wk, ws, args) {
            Ok(rendered) => CmdStepOutcome::Finished {
                exit_code: 0,
                stdout: if is_stderr {
                    String::new()
                } else {
                    rendered.clone()
                },
                stderr: if is_stderr { rendered } else { String::new() },
            },
            Err(err) => fail_outcome(err),
        }
    }

    fn exec_run_callback_cmd(
        &mut self,
        callback: CallbackKind,
        for_every_window: bool,
        window_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        match callback {
            CallbackKind::OnFocusChanged => CmdStepOutcome::PushShell {
                shell: self.config.on_focus_changed.clone(),
                anchor_window: window_id.map(WindowId),
                anchor_workspace: None,
                preserve_stdin: true,
                increment_depth: true,
            },
            CallbackKind::OnFocusedMonitorChanged => CmdStepOutcome::PushShell {
                shell: self.config.on_focused_monitor_changed.clone(),
                anchor_window: None,
                anchor_workspace: None,
                preserve_stdin: true,
                increment_depth: true,
            },
            CallbackKind::OnWindowDetected if for_every_window => {
                let mut windows: Vec<(WindowId, WindowKey)> = self
                    .world
                    .windows()
                    .iter()
                    .filter(|(_, w)| w.is_focusable_inhabited())
                    .map(|(wk, w)| (w.id, wk))
                    .collect();
                windows.sort_by_key(|&(wid, _)| wid);
                let ctx = FormatContext {
                    world: &self.world,
                    profile: self.profile,
                    during_startup: self.during_startup,
                };
                let mut items = Vec::new();
                for (wid, wk) in windows {
                    let win_app_id = self.world.windows()[wk].app_id.as_str();
                    let mut runs = Vec::new();
                    for cb in &self.config.on_window_detected {
                        if super::format_eval::callback_matches_window(&ctx, cb, wk) {
                            if !self.window_detected_overridden_by_app_launch(cb, win_app_id) {
                                runs.push(cb.run.clone());
                            }
                            if !cb.check_further_callbacks {
                                break;
                            }
                        }
                    }
                    if !runs.is_empty() {
                        items.push((wid, Shell::Seq(runs)));
                    }
                }
                if items.is_empty() {
                    ok_outcome(String::new())
                } else {
                    CmdStepOutcome::PushAnchoredShells {
                        items,
                        increment_depth: true,
                    }
                }
            }
            CallbackKind::OnWindowDetected => {
                // Execute matching `[[on-window-detected]]` rules inline on `tx.frames` (enforcing
                // `MAX_TX_RECURSION_DEPTH = 16`) without filtering by `fired_window_callbacks`!
                let wk = match self.resolve_required_window(window_id, tx) {
                    Ok(wk) => wk,
                    Err(err) => return fail_outcome(err),
                };
                let wid = self.world.windows()[wk].id;
                let win_app_id = self.world.windows()[wk].app_id.as_str();
                let ctx = FormatContext {
                    world: &self.world,
                    profile: self.profile,
                    during_startup: self.during_startup,
                };
                let mut runs = Vec::new();
                for cb in &self.config.on_window_detected {
                    if super::format_eval::callback_matches_window(&ctx, cb, wk) {
                        if !self.window_detected_overridden_by_app_launch(cb, win_app_id) {
                            runs.push(cb.run.clone());
                        }
                        if !cb.check_further_callbacks {
                            break;
                        }
                    }
                }
                if runs.is_empty() {
                    ok_outcome(String::new())
                } else {
                    CmdStepOutcome::PushShell {
                        shell: Shell::Seq(runs),
                        anchor_window: Some(wid),
                        anchor_workspace: None,
                        preserve_stdin: true,
                        increment_depth: true,
                    }
                }
            }
        }
    }

    fn exec_test_cmd(
        &mut self,
        cmd: &CmdArgs,
        lhs: aero_cli_args::FormatVar,
        op: aero_cli_args::InfixOperator,
        rhs: &str,
        negate: bool,
        tx: &ActiveTransaction,
    ) -> CmdStepOutcome {
        let resolved = match self.resolve_live_focus(None, None, tx) {
            Ok(r) => r,
            Err(err) => return fail_outcome(err),
        };
        let wk = resolved.window;
        if matches!(
            lhs,
            aero_cli_args::FormatVar::Window(aero_cli_args::WindowFormatVar::WindowTitle)
        ) && let Some(wk) = wk
            && matches!(
                self.world.windows()[wk].title_hydration,
                aero_core::TitleHydrationState::Unhydrated { .. }
            )
            && let Some(handle) = self.world.windows()[wk].platform_handle()
        {
            let pid = self.world.windows()[wk].pid;
            let token = self.alloc_cmd_token();
            self.backend.fetch_window_titles_async(token, vec![handle]);
            return CmdStepOutcome::Suspend {
                token,
                kind: PendingRpcKind::FetchTitlesThenResume {
                    cmd: cmd.clone(),
                    requested_handles: vec![handle],
                },
                pid_hint: Some(pid),
            };
        }
        let ctx = FormatContext {
            world: &self.world,
            profile: self.profile,
            during_startup: self.during_startup,
        };
        let ws = resolved.workspace;
        match eval_test_predicate(&ctx, wk, ws, lhs, op, rhs, negate) {
            Ok(true) => ok_outcome(String::new()),
            Ok(false) => CmdStepOutcome::Finished {
                exit_code: ExitCode::False.as_i32(),
                stdout: String::new(),
                stderr: String::new(),
            },
            Err(err) => fail_outcome(err),
        }
    }

    fn exec_mode_cmd(&mut self, target_mode: &str) -> CmdStepOutcome {
        if !self.config.modes.contains_key(target_mode) {
            return fail_outcome(format!("Unknown mode '{target_mode}'"));
        }
        if self.hotkeys_suspended {
            let prev = self.active_mode.replace(target_mode.to_owned());
            if prev.as_deref() != Some(target_mode) {
                self.hub.publish(&aero_ipc::ServerEvent::ModeChanged {
                    mode: Some(target_mode.to_owned()),
                });
            }
            self.sync_tray_state();
            return ok_outcome(String::new());
        }
        let keymap = self
            .config
            .keymaps
            .iter()
            .find(|km| km.mode == target_mode)
            .cloned()
            .unwrap_or_else(|| aero_platform::CompiledKeymap {
                mode: target_mode.to_owned(),
                bindings: Vec::new(),
            });
        let token = self.alloc_cmd_token();
        self.latest_bindings_token = Some(token);
        self.backend
            .set_foreground_bindings_async(token, target_mode, Arc::new(keymap));
        CmdStepOutcome::Suspend {
            token,
            kind: PendingRpcKind::SetActiveMode {
                target_mode: target_mode.to_owned(),
            },
            pid_hint: None,
        }
    }

    fn exec_enable_cmd(&mut self, target_state: ToggleArg, fail_if_noop: bool) -> CmdStepOutcome {
        let want = match target_state {
            ToggleArg::On => true,
            ToggleArg::Off => false,
            ToggleArg::Toggle => !self.enabled,
        };
        if want == self.enabled {
            if fail_if_noop {
                return fail_outcome("Enable state unchanged");
            }
            return ok_outcome(String::new());
        }
        self.set_enabled(want);
        self.config_generation = self.config_generation.saturating_add(1);
        self.sync_runtime_backend_config();
        if want {
            self.cancel_gnome_disable();
            self.last_dispatched_rects.clear();
            let restore_mode = if self.config.modes.contains_key("main") {
                Some("main".to_owned())
            } else {
                self.config.modes.keys().next().cloned()
            };
            self.sync_tray_state();
            if let Some(mode_name) = restore_mode {
                return self.exec_mode_cmd(&mode_name);
            }
            ok_outcome(String::new())
        } else {
            self.abort_active_user_drag();
            // Non-blocking disable (`TDD.md §5.1`, `AGENTS.md §1.2`):
            // Clear the reload-race hash so re-enabling later watches future edits without
            // retroactively auto-reloading edits written while disabled.
            self.last_loaded_config_hash = None;
            // 1. Drop queued non-`enable` transactions;
            self.lane2_tx_queue.clear();
            // 2. Emit non-blocking Stage A unhide plan so `PlanCoordinator` unhides off-Brain
            //    and prunes `recovery.json` (never blocking Brain 1500ms or leaving stale WAL!);
            self.emit_enable_off_unhide_plan();
            // 3. Ungrab non-resume OS hotkeys & emit `ModeChanged { mode: None }`!
            self.active_mode = None;
            if !self.hotkeys_suspended {
                let (disabled_mode, disabled_keymap) = self.disabled_resume_keymap();
                let tok = self.alloc_cmd_token();
                self.latest_bindings_token = Some(tok);
                self.pending_bg_rpc_tokens.insert(
                    tok,
                    super::BgRpcKind::SetBindings {
                        mode: disabled_mode.clone(),
                        fallback_to_main: false,
                    },
                );
                self.backend
                    .set_active_bindings_async(tok, &disabled_mode, disabled_keymap);
            }
            self.hub
                .publish(&aero_ipc::ServerEvent::ModeChanged { mode: None });
            self.sync_tray_state();
            ok_outcome(String::new())
        }
    }

    fn exec_reload_config(&mut self, dry_run: bool, warnings_as_errors: bool) -> CmdStepOutcome {
        if self.read_only_daemon {
            return fail_outcome("Command 'reload-config' is forbidden in --read-only mode");
        }
        if !self.enabled {
            return fail_outcome("AeroGrid is disabled (run 'aerogrid enable on' to re-enable)");
        }
        if !self.sync_plan_execution {
            let token = self.alloc_cmd_token();
            self.pending_async_reloads
                .push_back(super::PendingReloadRequest {
                    token,
                    explicit_path: self.explicit_config_path.clone(),
                });
            return CmdStepOutcome::Suspend {
                token,
                kind: PendingRpcKind::ReloadConfig {
                    dry_run,
                    warnings_as_errors,
                },
                pid_hint: None,
            };
        }

        // Deterministic sync L4 test path: read configured file if set, otherwise reload embedded
        // default without probing host user `$HOME` so tests never leak developer dotfiles.
        let loaded = if let Some(path) = self
            .explicit_config_path
            .as_deref()
            .or(self.config_path.as_deref())
        {
            match crate::config_discovery::load_config_source_blocking(Some(path)) {
                Ok(src) => src,
                Err(err) => {
                    return CmdStepOutcome::Finished {
                        exit_code: ExitCode::Error.as_i32(),
                        stdout: err,
                        stderr: String::new(),
                    };
                }
            }
        } else {
            let raw_toml = aero_config::DEFAULT_CONFIG_TOML.to_owned();
            let content_hash = *blake3::hash(raw_toml.as_bytes()).as_bytes();
            crate::config_discovery::LoadedConfigSource {
                raw_toml,
                active_path: None,
                content_hash,
                merge_defaults: false,
            }
        };
        self.apply_reloaded_config_toml(loaded, dry_run, warnings_as_errors)
    }

    /// Parses and applies a reloaded TOML document (`TDD.md §4.4`):
    /// - Parse errors -> `stdout`, warnings -> `stderr` (or `stdout` if `--warnings-as-errors`)
    /// - Re-binds active mode keymap ONLY when `self.enabled` (falling back to `"main"` if removed)
    /// - Updates `config_path`, `last_loaded_config_hash`, and bumps `config_generation` on apply
    /// - Passes real host `std::env::vars()` as `inherited_env`.
    #[allow(clippy::too_many_lines)]
    pub(super) fn apply_reloaded_config_toml(
        &mut self,
        loaded: crate::config_discovery::LoadedConfigSource,
        dry_run: bool,
        warnings_as_errors: bool,
    ) -> CmdStepOutcome {
        let opts = ParseOptions {
            active_profile: self.profile,
            inherited_env: std::env::vars().collect(),
            running_experimental_native_tabs: Some(self.config.experimental_native_tabs),
            merge_defaults: loaded.merge_defaults,
        };
        let parsed = parse_config_str(&loaded.raw_toml, &opts);
        let format_lines = |items: &[aero_config::ConfigDiagnostic]| {
            items
                .iter()
                .map(aero_config::ConfigDiagnostic::format_upstream)
                .collect::<Vec<_>>()
        };
        let mut error_lines = format_lines(&parsed.errors);
        let mut warning_lines = format_lines(&parsed.warnings);
        if warnings_as_errors {
            error_lines.append(&mut warning_lines);
        }
        let has_errors = !error_lines.is_empty();

        if !dry_run && parsed.allow_reload_config() {
            self.inline.cancel();
            let (new_cfg, profiles) = super::InlineRuleProfiles::split(parsed);
            let monitors: Vec<_> = self
                .world
                .monitor_order()
                .iter()
                .map(|&mk| self.world.monitors()[mk].info.clone())
                .collect();
            let old_orient = self.world.settings.default_root_orientation;
            self.world.settings = build_core_settings(&new_cfg, &monitors);
            self.world.sync_preferred_monitors();
            let new_orient = self.world.settings.default_root_orientation;
            self.runtime_gaps = super::RuntimeGaps::default();
            self.config = new_cfg;
            self.config_path = loaded.active_path;
            self.last_loaded_config_hash = Some(loaded.content_hash);
            self.inline.revision = Some(loaded.content_hash);
            self.inline.profiles = profiles;
            if let Some(editor) = &self.settings_editor {
                editor.accepted(loaded.content_hash);
            }
            self.config_generation = self.config_generation.saturating_add(1);
            self.inline.rule_generation = self.config_generation;
            self.sync_runtime_backend_config();
            self.sync_start_at_login(false);
            self.clear_all_clamped_windows();
            self.world.gc_and_sync_workspaces();
            if old_orient != new_orient && new_orient == aero_core::DefaultRootOrientation::Auto {
                self.world.sync_empty_workspaces_auto_orientation();
            }
            self.world.refresh_model();

            // Repair active_mode and re-bind OS hotkeys ONLY when enabled (`H2`, `M1 #8`).
            if self.enabled {
                let prev_mode = self.active_mode.clone();
                let target_mode = self
                    .active_mode
                    .as_ref()
                    .filter(|m| self.config.modes.contains_key(*m))
                    .cloned()
                    .or_else(|| {
                        self.config
                            .modes
                            .contains_key("main")
                            .then(|| "main".to_owned())
                    })
                    .or_else(|| self.config.modes.keys().next().cloned());
                self.active_mode.clone_from(&target_mode);
                if prev_mode != target_mode {
                    self.hub.publish(&aero_ipc::ServerEvent::ModeChanged {
                        mode: target_mode.clone(),
                    });
                }
                if !self.hotkeys_suspended
                    && let Some(ref mode_name) = target_mode
                {
                    let keymap = self
                        .config
                        .keymaps
                        .iter()
                        .find(|km| &km.mode == mode_name)
                        .cloned()
                        .unwrap_or_else(|| aero_platform::CompiledKeymap {
                            mode: mode_name.clone(),
                            bindings: Vec::new(),
                        });
                    let tok = self.alloc_cmd_token();
                    self.latest_bindings_token = Some(tok);
                    self.pending_bg_rpc_tokens.insert(
                        tok,
                        super::BgRpcKind::SetBindings {
                            mode: mode_name.clone(),
                            fallback_to_main: mode_name != "main",
                        },
                    );
                    self.backend
                        .set_active_bindings_async(tok, mode_name, Arc::new(keymap));
                }
            }
            self.sync_tray_state();
        }

        CmdStepOutcome::Finished {
            exit_code: if has_errors {
                ExitCode::Error.as_i32()
            } else {
                0
            },
            stdout: error_lines.join("\n"),
            stderr: warning_lines.join("\n"),
        }
    }

    pub(super) fn apply_move_mouse_with_pointer(
        &mut self,
        target: MouseTarget,
        fail_if_noop: bool,
        pointer: Option<Point>,
    ) -> (i32, String) {
        let gf = self.world.global_focus();
        let rect = match target {
            MouseTarget::MonitorLazyCenter | MouseTarget::MonitorForceCenter => {
                let mk = self.world.workspaces()[gf.workspace].monitor();
                self.world.monitors()[mk].info.rect
            }
            MouseTarget::WindowLazyCenter | MouseTarget::WindowForceCenter => {
                let Some(wk) = gf.window else {
                    return (
                        ExitCode::Error.as_i32(),
                        "No focused window for move-mouse".to_owned(),
                    );
                };
                let win = &self.world.windows()[wk];
                win.last_physical_rect
                    .or(win.floating_rect)
                    .unwrap_or(win.last_restore_rect)
            }
        };
        let is_lazy = matches!(
            target,
            MouseTarget::MonitorLazyCenter | MouseTarget::WindowLazyCenter
        );
        if is_lazy && pointer.is_some_and(|pt| rect.contains_point(pt)) {
            if fail_if_noop {
                return (
                    ExitCode::Error.as_i32(),
                    "Mouse is already inside target rect".to_owned(),
                );
            }
            return (0, String::new());
        }
        self.pending_warp_pointer = Some(rect.center());
        (0, String::new())
    }

    /// Unified strict target resolver matching upstream `cmdResolveTargetOrReportError.swift:10-37`
    /// (`--window-id` -> `--workspace` -> `AEROGRID_WINDOW_ID` -> `AEROGRID_WORKSPACE` -> `global_focus`).
    /// Never silently falls back to `global_focus` when an explicit/env window or workspace ID is stale (`H3`, `H4`).
    fn resolve_live_focus(
        &self,
        explicit_window_id: Option<u64>,
        explicit_workspace: Option<&LogicalWorkspaceName>,
        tx: &ActiveTransaction,
    ) -> Result<ResolvedLiveFocus, String> {
        if let Some(id) = explicit_window_id {
            let wk = self
                .world
                .window_by_id(WindowId(id))
                .ok_or_else(|| format!("Window {id} not found"))?;
            if self.world.windows()[wk].is_pending_close() {
                return Err(format!("Window {id} is pending close"));
            }
            let ws = self
                .world
                .window_workspace(wk)
                .ok_or_else(|| format!("Window {id} doesn't belong to any workspace"))?;
            return Ok(ResolvedLiveFocus {
                workspace: ws,
                window: Some(wk),
            });
        }
        if let Some(ws_name) = explicit_workspace {
            let &ws = self
                .world
                .workspace_by_name()
                .get(ws_name)
                .ok_or_else(|| format!("Workspace '{ws_name}' not found"))?;
            return Ok(ResolvedLiveFocus {
                workspace: ws,
                window: self.world.most_recent_focusable_window(ws),
            });
        }
        if let Some(id) = tx.anchor_window {
            let wk = self.world.window_by_id(id).ok_or_else(|| {
                format!("Invalid window-id {} specified in AEROGRID_WINDOW_ID", id.0)
            })?;
            if self.world.windows()[wk].is_pending_close() {
                return Err(format!("Window {} is pending close", id.0));
            }
            let ws = self
                .world
                .window_workspace(wk)
                .ok_or_else(|| format!("Window {} doesn't belong to any workspace", id.0))?;
            return Ok(ResolvedLiveFocus {
                workspace: ws,
                window: Some(wk),
            });
        }
        if let Some(ref ws_name) = tx.anchor_workspace {
            let &ws = self.world.workspace_by_name().get(ws_name).ok_or_else(|| {
                format!("Invalid workspace '{ws_name}' specified in AEROGRID_WORKSPACE")
            })?;
            return Ok(ResolvedLiveFocus {
                workspace: ws,
                window: self.world.most_recent_focusable_window(ws),
            });
        }
        let gf = self.world.global_focus();
        Ok(ResolvedLiveFocus {
            workspace: gf.workspace,
            window: gf.window,
        })
    }

    fn resolve_optional_window(
        &self,
        explicit_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> Result<Option<WindowKey>, String> {
        Ok(self.resolve_live_focus(explicit_id, None, tx)?.window)
    }

    fn resolve_required_window(
        &self,
        explicit_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> Result<WindowKey, String> {
        self.resolve_optional_window(explicit_id, tx)?
            .ok_or_else(|| "No window is focused".to_owned())
    }

    /// Resolves a target window while permitting unparented (`NativeMinimized`) explicit/env
    /// `--window-id` targets (`v0.4.0 H2`: `_NET_CLOSE_WINDOW` and non-relative `_NET_WM_DESKTOP`).
    fn resolve_required_window_allow_unparented(
        &self,
        explicit_id: Option<u64>,
        tx: &ActiveTransaction,
    ) -> Result<WindowKey, String> {
        if let Some(id) = explicit_id {
            let wk = self
                .world
                .window_by_id(WindowId(id))
                .ok_or_else(|| format!("Window {id} not found"))?;
            if self.world.windows()[wk].is_pending_close() {
                return Err(format!("Window {id} is pending close"));
            }
            return Ok(wk);
        }
        if let Some(id) = tx.anchor_window {
            let wk = self.world.window_by_id(id).ok_or_else(|| {
                format!("Invalid window-id {} specified in AEROGRID_WINDOW_ID", id.0)
            })?;
            if self.world.windows()[wk].is_pending_close() {
                return Err(format!("Window {} is pending close", id.0));
            }
            return Ok(wk);
        }
        self.resolve_required_window(None, tx)
    }

    fn resolve_workspace(
        &self,
        explicit: Option<&LogicalWorkspaceName>,
        tx: &ActiveTransaction,
    ) -> WorkspaceKey {
        if let Some(name) = explicit.or(tx.anchor_workspace.as_ref())
            && let Some(&ws) = self.world.workspace_by_name().get(name)
        {
            return ws;
        }
        self.world.global_focus().workspace
    }

    fn resolve_workspace_target(
        &self,
        current_ws: WorkspaceKey,
        target: &WorkspaceTarget,
        wrap_around: bool,
        explicit_stdin: Option<bool>,
        stdin: &str,
    ) -> Result<LogicalWorkspaceName, String> {
        match target {
            WorkspaceTarget::Direct(name) => Ok(name.clone()),
            WorkspaceTarget::Relative(rel) => {
                // Match upstream `WorkspaceCmdArgs.swift:42`: `explicitStdinFlag ?? false` (`M5`).
                let use_stdin = explicit_stdin.unwrap_or(false);
                let candidates: Vec<LogicalWorkspaceName> = if use_stdin {
                    let mut parsed = Vec::new();
                    for tok in stdin.split_whitespace() {
                        parsed.push(
                            LogicalWorkspaceName::parse(tok)
                                .map_err(|err| format!("Invalid workspace '{tok}': {err}"))?,
                        );
                    }
                    parsed
                } else {
                    let cur_mon = self.world.workspaces()[current_ws].monitor();
                    let mut on_mon: Vec<LogicalWorkspaceName> = self
                        .world
                        .workspace_by_name()
                        .iter()
                        .filter(|&(_, &ws)| {
                            ws == current_ws || self.world.workspaces()[ws].monitor() == cur_mon
                        })
                        .map(|(name, _)| name.clone())
                        .collect();
                    on_mon.sort();
                    on_mon.dedup();
                    on_mon
                };
                if candidates.is_empty() {
                    return Err("The list of workspaces is empty".to_owned());
                }
                let cur_name = &self.world.workspaces()[current_ws].name;
                let step = match rel {
                    NextPrev::Next => 1isize,
                    NextPrev::Prev => -1isize,
                };
                let next_idx: isize = candidates
                    .iter()
                    .position(|n| n == cur_name)
                    .map_or(0, |idx| {
                        isize::try_from(idx).unwrap_or(0).saturating_add(step)
                    });
                let len = isize::try_from(candidates.len()).unwrap_or(isize::MAX);
                if (0..len).contains(&next_idx) {
                    let u = usize::try_from(next_idx).unwrap_or(0);
                    Ok(candidates[u].clone())
                } else if wrap_around {
                    let wrapped = next_idx.rem_euclid(len);
                    let u = usize::try_from(wrapped).unwrap_or(0);
                    Ok(candidates[u].clone())
                } else if next_idx >= len {
                    Err("Reached the end of the supplied workspaces list".to_owned())
                } else {
                    Err("Reached the beginning of the supplied workspaces list".to_owned())
                }
            }
        }
    }

    fn resolve_monitor_target(
        &self,
        target: &MonitorTargetArg,
        wrap_around: bool,
    ) -> Result<MonitorTarget, String> {
        match target {
            MonitorTargetArg::Direction(d) => Ok(MonitorTarget::Direction {
                dir: map_dir(*d),
                wrap: wrap_around,
            }),
            MonitorTargetArg::Relative(NextPrev::Next) => {
                Ok(MonitorTarget::Next { wrap: wrap_around })
            }
            MonitorTargetArg::Relative(NextPrev::Prev) => {
                Ok(MonitorTarget::Prev { wrap: wrap_around })
            }
            MonitorTargetArg::Patterns(descs) => {
                let monitors: Vec<_> = self
                    .world
                    .monitor_order()
                    .iter()
                    .map(|&mk| self.world.monitors()[mk].info.clone())
                    .collect();
                for desc in descs {
                    if let Some(matched) = resolve_monitor_description(desc, &monitors)
                        && let Some(idx) = monitors.iter().position(|m| m.id == matched.id)
                    {
                        return Ok(MonitorTarget::Index(idx));
                    }
                }
                Err("No monitor matched target pattern".to_owned())
            }
        }
    }

    fn resolve_monitor_key_from(
        &self,
        origin: aero_core::MonitorKey,
        target: MonitorTarget,
    ) -> Option<aero_core::MonitorKey> {
        let order = self.world.monitor_order();
        let cur_idx = order.iter().position(|&k| k == origin)?;
        match target {
            MonitorTarget::Index(i) => order.get(i).copied(),
            MonitorTarget::Next { wrap } => {
                if cur_idx + 1 < order.len() {
                    Some(order[cur_idx + 1])
                } else if wrap {
                    order.first().copied()
                } else {
                    None
                }
            }
            MonitorTarget::Prev { wrap } => {
                if cur_idx > 0 {
                    Some(order[cur_idx - 1])
                } else if wrap {
                    order.last().copied()
                } else {
                    None
                }
            }
            MonitorTarget::Direction { dir, wrap } => {
                aero_core::focus::find_monitor_in_direction(&self.world, origin, dir, wrap)
            }
        }
    }

    fn clear_all_clamped_windows(&mut self) {
        let cleared = self.geometry_fsm.clear_all_clamped();
        for h in cleared {
            if let Some(wk) = self.world.window_by_handle(h) {
                self.world
                    .set_window_manageability(wk, Manageability::Managed);
            }
        }
        self.last_dispatched_rects.clear();
    }
}

const fn map_dir(dir: DirectionArg) -> CardinalDirection {
    match dir {
        DirectionArg::Left => CardinalDirection::Left,
        DirectionArg::Right => CardinalDirection::Right,
        DirectionArg::Up => CardinalDirection::Up,
        DirectionArg::Down => CardinalDirection::Down,
    }
}

fn map_layout_targets(descs: &[LayoutDescription]) -> Vec<LayoutToggleTarget> {
    descs
        .iter()
        .map(|&d| match d {
            LayoutDescription::Tiles => LayoutToggleTarget::Tiles,
            LayoutDescription::Accordion => LayoutToggleTarget::Accordion,
            LayoutDescription::Horizontal => LayoutToggleTarget::Horizontal,
            LayoutDescription::Vertical => LayoutToggleTarget::Vertical,
            LayoutDescription::HTiles => LayoutToggleTarget::HTiles,
            LayoutDescription::VTiles => LayoutToggleTarget::VTiles,
            LayoutDescription::HAccordion => LayoutToggleTarget::HAccordion,
            LayoutDescription::VAccordion => LayoutToggleTarget::VAccordion,
            LayoutDescription::Tiling => LayoutToggleTarget::Tiling,
            LayoutDescription::Floating => LayoutToggleTarget::Floating,
        })
        .collect()
}

fn result_bool_outcome<E: std::fmt::Display>(res: Result<bool, E>) -> CmdStepOutcome {
    match res {
        Ok(true | false) => ok_outcome(String::new()),
        Err(err) => fail_outcome(err.to_string()),
    }
}

fn ok_outcome(stdout: String) -> CmdStepOutcome {
    CmdStepOutcome::Finished {
        exit_code: 0,
        stdout,
        stderr: String::new(),
    }
}

fn fail_outcome(stderr: impl Into<String>) -> CmdStepOutcome {
    CmdStepOutcome::Finished {
        exit_code: ExitCode::Error.as_i32(),
        stdout: String::new(),
        stderr: stderr.into(),
    }
}

#[allow(dead_code)]
const fn _assert_orientation_imported(_: Orientation) {}
