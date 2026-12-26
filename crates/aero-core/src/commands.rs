//! Core pure WM command executors (`focus`, `move`, `swap`, `layout`, `split`, `join-with`,
//! `flatten-workspace-tree`, `balance-sizes`, `resize`, `fullscreen`, `workspace`,
//! `move-node-to-workspace`, `move-workspace-to-monitor`, `focus-monitor`, `summon-workspace`).

use aero_cli_args::LogicalWorkspaceName;
use smallvec::SmallVec;
use thiserror::Error;

use crate::focus::{
    CardinalDirection, FloatingFocusProjection, FocusBoundaries, FocusBoundariesAction,
    FocusOptions, find_monitor_in_direction,
};
use crate::layout::{ResizeDimension, ResizeMode};
use crate::world::{
    ContainerKey, ContainerLifeStatus, ContainerParent, LastClosedOrigin, LayoutKind, MonitorKey,
    MruPolicy, Orientation, TilingChild, WindowId, WindowKey, WindowPlacement, WorkspaceKey,
    WorldState,
};

/// Maximum runtime gap (logical px) accepted by [`WorldState::cmd_gaps`].
pub const MAX_RUNTIME_GAP_PX: i32 = 256;

/// Target axes for runtime gap adjustment (`gaps` command).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapsTarget {
    All,
    Inner,
    InnerHorizontal,
    InnerVertical,
    Outer,
}

impl GapsTarget {
    pub const fn includes_outer(self) -> bool {
        matches!(self, Self::All | Self::Outer)
    }

    pub const fn includes_inner_horizontal(self) -> bool {
        matches!(self, Self::All | Self::Inner | Self::InnerHorizontal)
    }

    pub const fn includes_inner_vertical(self) -> bool {
        matches!(self, Self::All | Self::Inner | Self::InnerVertical)
    }
}

fn adjust_gap(current: i32, mode: ResizeMode) -> (i32, bool) {
    let eff_current = current.max(0);
    let base = eff_current.clamp(0, MAX_RUNTIME_GAP_PX);
    let next = match mode {
        ResizeMode::Set(v) => v.clamp(0, MAX_RUNTIME_GAP_PX),
        ResizeMode::Add(d) => base.saturating_add(d).clamp(0, MAX_RUNTIME_GAP_PX),
        ResizeMode::Sub(d) => base.saturating_sub(d).clamp(0, MAX_RUNTIME_GAP_PX),
    };
    (next, next != eff_current)
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CommandError {
    #[error("no focused window available for command")]
    NoFocusedWindow,
    #[error("target window {0:?} does not exist")]
    WindowNotFound(WindowId),
    #[error("cannot focus workspace-less window (minimized or popup)")]
    UnfocusableWindow,
    #[error("focus reached boundary with --boundaries-action fail")]
    HitBoundary,
    #[error("split is disallowed when enable-normalization-flatten-containers = true")]
    SplitForbiddenWhenFlattenEnabled,
    #[error("no previous workspace recorded")]
    NoPreviousWorkspace,
    #[error("target monitor not found")]
    MonitorNotFound,
    #[error("command is unsupported for window's current placement")]
    UnsupportedForPlacement,
    #[error("workspace is force-assigned to a different monitor")]
    WorkspaceForceAssigned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    Direction(CardinalDirection),
    DfsNext,
    DfsPrev,
    DfsIndex(usize),
    WindowId(WindowId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutToggleTarget {
    Tiles,
    Accordion,
    Horizontal,
    Vertical,
    HTiles,
    VTiles,
    HAccordion,
    VAccordion,
    Tiling,
    Floating,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapTarget {
    Direction(CardinalDirection),
    DfsNext,
    DfsPrev,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SwapOptions {
    pub wrap_around: bool,
    pub swap_focus: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MoveBoundaries {
    #[default]
    Workspace,
    AllMonitorsOuterFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MoveBoundariesAction {
    Stop,
    Fail,
    #[default]
    CreateImplicitContainer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MoveOptions {
    pub boundaries: MoveBoundaries,
    pub boundaries_action: MoveBoundariesAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitOrientation {
    Horizontal,
    Vertical,
    Opposite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleMode {
    On,
    Off,
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorTarget {
    Next { wrap: bool },
    Prev { wrap: bool },
    Direction { dir: CardinalDirection, wrap: bool },
    Index(usize),
}

#[derive(Clone, Copy)]
enum LayoutSubject {
    Floating {
        win: WindowKey,
        ws: WorkspaceKey,
    },
    TilingContainer {
        container: ContainerKey,
        win: Option<WindowKey>,
        ws: WorkspaceKey,
    },
}

const fn matches_layout_target(
    container_state: Option<(ContainerKey, LayoutKind, Orientation)>,
    t: LayoutToggleTarget,
) -> bool {
    match t {
        LayoutToggleTarget::Floating => container_state.is_none(),
        LayoutToggleTarget::Tiling => container_state.is_some(),
        LayoutToggleTarget::Tiles => {
            matches!(container_state, Some((_, LayoutKind::Tiles, _)))
        }
        LayoutToggleTarget::Accordion => {
            matches!(container_state, Some((_, LayoutKind::Accordion, _)))
        }
        LayoutToggleTarget::Horizontal => {
            matches!(container_state, Some((_, _, Orientation::Horizontal)))
        }
        LayoutToggleTarget::Vertical => {
            matches!(container_state, Some((_, _, Orientation::Vertical)))
        }
        LayoutToggleTarget::HTiles => matches!(
            container_state,
            Some((_, LayoutKind::Tiles, Orientation::Horizontal))
        ),
        LayoutToggleTarget::VTiles => matches!(
            container_state,
            Some((_, LayoutKind::Tiles, Orientation::Vertical))
        ),
        LayoutToggleTarget::HAccordion => matches!(
            container_state,
            Some((_, LayoutKind::Accordion, Orientation::Horizontal))
        ),
        LayoutToggleTarget::VAccordion => matches!(
            container_state,
            Some((_, LayoutKind::Accordion, Orientation::Vertical))
        ),
    }
}

impl WorldState {
    pub(crate) fn finalize_command(&mut self) {
        self.normalize_all_workspaces();
        self.layout_all_visible_workspaces();
        self.repair_focus_if_invalid();
        #[cfg(debug_assertions)]
        self.assert_invariants(true, true);
    }

    /// Executes `focus` (cardinal, DFS, or `--window-id`, TDD.md §3.4).
    pub fn cmd_focus(
        &mut self,
        target: FocusTarget,
        options: FocusOptions,
    ) -> Result<bool, CommandError> {
        let result = match target {
            FocusTarget::WindowId(id) => self.cmd_focus_by_id(id),
            FocusTarget::Direction(dir) => self.cmd_focus_direction(dir, options),
            FocusTarget::DfsNext => self.cmd_focus_dfs_step(true, options),
            FocusTarget::DfsPrev => self.cmd_focus_dfs_step(false, options),
            FocusTarget::DfsIndex(index) => self.cmd_focus_dfs_index(index, options),
        };
        self.clear_last_closed_origin();
        self.finalize_command();
        result
    }

    fn cmd_focus_by_id(&mut self, id: WindowId) -> Result<bool, CommandError> {
        let Some(wk) = self.window_by_id(id) else {
            return Err(CommandError::WindowNotFound(id));
        };
        if !self.focus_window(wk, true) {
            return Err(CommandError::UnfocusableWindow);
        }
        Ok(true)
    }

    fn cmd_focus_direction(
        &mut self,
        dir: CardinalDirection,
        options: FocusOptions,
    ) -> Result<bool, CommandError> {
        let ws = self.global_focus.workspace;
        self.ensure_virtual_rects_fresh(ws);

        // Honor immediately chained `close; focus <dir>` from the closed window's origin BEFORE
        // consulting the MRU-repaired `global_focus.window` (TDD.md §3.1).
        if let Some(closed) = self.last_closed_origin
            && closed.workspace == ws
            && let Some(found) = self.focus_from_closed_origin(closed, dir, options.ignore_floating)
        {
            return Ok(self.focus_window(found, false));
        }

        let proj = FloatingFocusProjection::build(self, ws, options.ignore_floating);
        let wrap_ws_directly = options.boundaries == FocusBoundaries::Workspace
            && options.boundaries_action == FocusBoundariesAction::WrapAroundTheWorkspace;

        if let Some(ref p) = proj {
            if let Some(origin_win) = self.global_focus.window {
                if let Some(next) = p.find_directional_neighbor(origin_win, dir, wrap_ws_directly) {
                    return Ok(self.focus_window(next, false));
                }
            } else if wrap_ws_directly && let Some(next) = p.wrap_around_workspace(dir) {
                return Ok(self.focus_window(next, false));
            }
        }

        self.handle_focus_boundary(ws, dir, options, proj.as_ref())
    }

    fn handle_focus_boundary(
        &mut self,
        ws: WorkspaceKey,
        dir: CardinalDirection,
        options: FocusOptions,
        proj: Option<&FloatingFocusProjection>,
    ) -> Result<bool, CommandError> {
        if options.boundaries == FocusBoundaries::AllMonitorsOuterFrame {
            let cur_mon = self.workspaces[ws].monitor;
            if let Some(next_mon) = find_monitor_in_direction(self, cur_mon, dir, false) {
                let target_ws = self.monitors[next_mon].visible_workspace;
                let _ = self.focus_workspace(target_ws);
                return Ok(true);
            }
            match options.boundaries_action {
                FocusBoundariesAction::WrapAroundTheWorkspace => {
                    if let Some(next) = proj.and_then(|p| p.wrap_around_workspace(dir)) {
                        return Ok(self.focus_window(next, false));
                    }
                    return Err(CommandError::NoFocusedWindow);
                }
                FocusBoundariesAction::WrapAroundAllMonitors => {
                    let wrapped_mon =
                        find_monitor_in_direction(self, cur_mon, dir, true).unwrap_or(cur_mon);
                    let target_ws = self.monitors[wrapped_mon].visible_workspace;
                    self.ensure_virtual_rects_fresh(target_ws);
                    // Destination monitors on `all-monitors-outer-frame` are not projected (TDD §3.4 #5).
                    let snapped = FloatingFocusProjection::build(self, target_ws, true)
                        .and_then(|dest| dest.find_snapped_leaf(dir.opposite()));
                    if let Some(win) = snapped {
                        self.promote_window_mru(win);
                    }
                    let _ = self.focus_workspace(target_ws);
                    if let Some(win) = snapped {
                        let _ = self.focus_window(win, false);
                    }
                    return Ok(true);
                }
                FocusBoundariesAction::Fail => return Err(CommandError::HitBoundary),
                FocusBoundariesAction::Stop => return Ok(false),
            }
        }

        match options.boundaries_action {
            FocusBoundariesAction::Fail => Err(CommandError::HitBoundary),
            FocusBoundariesAction::WrapAroundTheWorkspace => Err(CommandError::NoFocusedWindow),
            FocusBoundariesAction::Stop | FocusBoundariesAction::WrapAroundAllMonitors => Ok(false),
        }
    }

    fn focus_from_closed_origin(
        &self,
        closed: LastClosedOrigin,
        dir: CardinalDirection,
        ignore_floating: bool,
    ) -> Option<WindowKey> {
        // First try structural lookup from the closed tiling slot's parent container.
        if let Some(raw_parent) = closed.parent_container
            && let Some(parent) = self.resolve_alive_container(raw_parent)
            && let Some(p_node) = self.containers.get(parent)
            && p_node.orientation == dir.orientation()
        {
            let candidate = if dir.is_positive() {
                ((closed.child_index + 1)..p_node.children.len())
                    .find(|&i| self.is_child_inhabited(p_node.children[i]))
                    .or_else(|| {
                        (closed.child_index..p_node.children.len())
                            .find(|&i| self.is_child_inhabited(p_node.children[i]))
                    })
            } else {
                (0..closed.child_index.min(p_node.children.len()))
                    .rev()
                    .find(|&i| self.is_child_inhabited(p_node.children[i]))
            };
            if let Some(idx) = candidate {
                let child = p_node.children[idx];
                if let Some(resolved) = self.resolved_through_must_be_flattened(child) {
                    return match resolved {
                        TilingChild::Window(wk) => Some(wk),
                        TilingChild::Container(ck) => self.most_recent_inhabited_tiling_window(ck),
                    };
                }
            }
        }

        // Fallback: geometric nearest neighbor from `closed.rect.center()`.
        let origin_c = closed.rect.center();
        let proj = FloatingFocusProjection::build(self, closed.workspace, ignore_floating)?;
        let leaves = proj.dfs_leaves();
        leaves
            .into_iter()
            .filter_map(|wk| {
                let w = self.windows.get(wk)?;
                let r = match w.placement {
                    WindowPlacement::Floating { .. } => w.floating_rect.or(w.last_virtual_rect)?,
                    _ => w.last_virtual_rect.or(w.floating_rect)?,
                };
                let c = r.center();
                let dx = i64::from(c.x) - i64::from(origin_c.x);
                let dy = i64::from(c.y) - i64::from(origin_c.y);
                let primary = match dir {
                    CardinalDirection::Right => dx,
                    CardinalDirection::Left => -dx,
                    CardinalDirection::Down => dy,
                    CardinalDirection::Up => -dy,
                };
                (primary > 0).then_some((dx.saturating_mul(dx) + dy.saturating_mul(dy), wk))
            })
            .min_by_key(|&(dist, _)| dist)
            .map(|(_, wk)| wk)
    }

    fn cmd_focus_dfs_step(
        &mut self,
        forward: bool,
        options: FocusOptions,
    ) -> Result<bool, CommandError> {
        let ws = self.global_focus.workspace;
        self.ensure_virtual_rects_fresh(ws);
        let Some(proj) = FloatingFocusProjection::build(self, ws, options.ignore_floating) else {
            return Err(CommandError::NoFocusedWindow);
        };
        let leaves = proj.dfs_leaves();
        let cur_idx = self
            .global_focus
            .window
            .and_then(|w| leaves.iter().position(|&leaf| leaf == w))
            .ok_or(CommandError::NoFocusedWindow)?;

        let next_idx = match forward {
            true if cur_idx + 1 < leaves.len() => Some(cur_idx + 1),
            false if cur_idx > 0 => Some(cur_idx - 1),
            _ => match options.boundaries_action {
                FocusBoundariesAction::WrapAroundTheWorkspace
                | FocusBoundariesAction::WrapAroundAllMonitors => {
                    if forward {
                        Some(0)
                    } else {
                        Some(leaves.len() - 1)
                    }
                }
                FocusBoundariesAction::Fail => return Err(CommandError::HitBoundary),
                FocusBoundariesAction::Stop => None,
            },
        };

        if let Some(idx) = next_idx {
            Ok(self.focus_window(leaves[idx], false))
        } else {
            Ok(false)
        }
    }

    fn cmd_focus_dfs_index(
        &mut self,
        index: usize,
        options: FocusOptions,
    ) -> Result<bool, CommandError> {
        let ws = self.global_focus.workspace;
        self.ensure_virtual_rects_fresh(ws);
        let Some(proj) = FloatingFocusProjection::build(self, ws, options.ignore_floating) else {
            return Ok(false);
        };
        let leaves = proj.dfs_leaves();
        if let Some(&wk) = leaves.get(index) {
            Ok(self.focus_window(wk, false))
        } else {
            Err(CommandError::HitBoundary)
        }
    }

    /// Moves the focused tiling window in `dir` with default workspace/implicit-container options.
    pub fn cmd_move(&mut self, dir: CardinalDirection) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        self.cmd_move_on(win, dir, MoveOptions::default())
    }

    /// Moves explicit window `win` in `dir` without mutating `global_focus` if `win` is not
    /// currently focused (`MoveCommand.swift`, `C6.4`, `H6`).
    pub fn cmd_move_on(
        &mut self,
        win: WindowKey,
        dir: CardinalDirection,
        options: MoveOptions,
    ) -> Result<bool, CommandError> {
        if !self.windows.contains_key(win) {
            return Err(CommandError::NoFocusedWindow);
        }
        if !matches!(self.windows[win].placement, WindowPlacement::Tiling { .. }) {
            return Err(CommandError::UnsupportedForPlacement);
        }

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let Some((parent, idx)) = self.nearest_alive_tiling_parent(TilingChild::Window(win)) else {
            return Err(CommandError::UnsupportedForPlacement);
        };
        let parent_orient = self.containers[parent].orientation;

        let moved = if parent_orient == dir.orientation() {
            if let Some(sib_idx) = self.inhabited_sibling_index(parent, idx, dir) {
                let raw_sibling = self.containers[parent].children[sib_idx];
                match self.resolved_through_must_be_flattened(raw_sibling) {
                    Some(TilingChild::Container(target_c)) => {
                        Ok(self.deep_move_in(win, target_c, dir))
                    }
                    Some(TilingChild::Window(_)) => {
                        let old_weight = self.windows[win].weight;
                        let _ = self.detach_tiling_child(TilingChild::Window(win));
                        if let Some(new_sib_idx) = self.containers[parent]
                            .children
                            .iter()
                            .position(|&c| c == raw_sibling)
                        {
                            let insert_at = new_sib_idx + usize::from(dir.is_positive());
                            self.windows[win].weight = old_weight;
                            self.attach_tiling_child(
                                parent,
                                TilingChild::Window(win),
                                Some(insert_at),
                                MruPolicy::PromoteToFront,
                            );
                            Ok(true)
                        } else {
                            Ok(false)
                        }
                    }
                    None => self.move_out(win, dir, options),
                }
            } else {
                self.move_out(win, dir, options)
            }
        } else {
            self.move_out(win, dir, options)
        };

        let moved = moved?;
        if self.global_focus.window == Some(win) {
            self.promote_window_mru(win);
        }
        self.finalize_command();
        Ok(moved)
    }

    /// Upstream `deepMoveIn` + `findDeepMoveInTargetRecursive` (`MoveCommand.swift:153-183`).
    fn deep_move_in(
        &mut self,
        win: WindowKey,
        target_container: ContainerKey,
        dir: CardinalDirection,
    ) -> bool {
        let Some(deep_target) = self
            .find_deep_move_in_target(TilingChild::Container(target_container), dir.orientation())
        else {
            return false;
        };
        match deep_target {
            TilingChild::Container(deep_c) => {
                let _ = self.detach_tiling_child(TilingChild::Window(win));
                let w = self.compute_auto_weight(deep_c);
                self.windows[win].weight = w;
                self.attach_tiling_child(
                    deep_c,
                    TilingChild::Window(win),
                    Some(0),
                    MruPolicy::PromoteToFront,
                );
                true
            }
            TilingChild::Window(deep_w) => {
                let Some((parent, deep_idx)) =
                    self.nearest_alive_tiling_parent(TilingChild::Window(deep_w))
                else {
                    return false;
                };
                let _ = self.detach_tiling_child(TilingChild::Window(win));
                let target_idx = self.containers[parent]
                    .children
                    .iter()
                    .position(|&ch| {
                        self.resolved_through_must_be_flattened(ch)
                            == Some(TilingChild::Window(deep_w))
                    })
                    .unwrap_or(deep_idx);
                let w = self.compute_auto_weight(parent);
                self.windows[win].weight = w;
                self.attach_tiling_child(
                    parent,
                    TilingChild::Window(win),
                    Some(target_idx + 1),
                    MruPolicy::PromoteToFront,
                );
                true
            }
        }
    }

    fn find_deep_move_in_target(
        &self,
        mut node: TilingChild,
        orientation: Orientation,
    ) -> Option<TilingChild> {
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            match node {
                TilingChild::Window(_) => return Some(node),
                TilingChild::Container(ck) => {
                    let c = self.containers.get(ck)?;
                    match c.life_status {
                        ContainerLifeStatus::Alive if c.orientation == orientation => {
                            return Some(TilingChild::Container(ck));
                        }
                        ContainerLifeStatus::Alive | ContainerLifeStatus::MustBeFlattened => {
                            let mru_child = c
                                .mru_order
                                .iter()
                                .copied()
                                .find(|&ch| self.is_child_inhabited(ch))
                                .or_else(|| {
                                    c.children
                                        .iter()
                                        .copied()
                                        .find(|&ch| self.is_child_inhabited(ch))
                                })?;
                            node = mru_child;
                        }
                        ContainerLifeStatus::DeadOrInvisible => return None,
                    }
                }
            }
        }
        None
    }

    /// Upstream `moveOut` (`MoveCommand.swift:100-151`): climbs until finding an `Alive` (or root)
    /// ancestor whose orientation matches `dir.orientation()`, or handles workspace/monitor
    /// boundaries per [`MoveOptions`].
    fn move_out(
        &mut self,
        win: WindowKey,
        dir: CardinalDirection,
        options: MoveOptions,
    ) -> Result<bool, CommandError> {
        let Some(WindowPlacement::Tiling {
            parent: mut proposed,
        }) = self.windows.get(win).map(|w| w.placement)
        else {
            return Err(CommandError::UnsupportedForPlacement);
        };

        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let Some(p_parent) = self.containers.get(proposed).map(|c| c.parent) else {
                return Ok(false);
            };
            match p_parent {
                ContainerParent::Container(gp) => {
                    let Some(gp_node) = self.containers.get(gp) else {
                        return Ok(false);
                    };
                    let gp_is_root = matches!(gp_node.parent, ContainerParent::Workspace(_));
                    let gp_alive = gp_is_root || gp_node.life_status == ContainerLifeStatus::Alive;
                    if gp_alive && gp_node.orientation == dir.orientation() {
                        let Some(own_idx) = gp_node
                            .children
                            .iter()
                            .position(|&c| c == TilingChild::Container(proposed))
                        else {
                            return Ok(false);
                        };
                        let _ = self.detach_tiling_child(TilingChild::Window(win));
                        let w = self.compute_auto_weight(gp);
                        self.windows[win].weight = w;
                        self.attach_tiling_child(
                            gp,
                            TilingChild::Window(win),
                            Some(own_idx + usize::from(dir.is_positive())),
                            MruPolicy::PromoteToFront,
                        );
                        return Ok(true);
                    }
                    proposed = gp;
                }
                ContainerParent::Workspace(ws) => {
                    if options.boundaries == MoveBoundaries::AllMonitorsOuterFrame {
                        let cur_mon = self.workspaces[ws].monitor;
                        if let Some(dst_mon) = find_monitor_in_direction(self, cur_mon, dir, false)
                        {
                            let dst_ws = self.monitors[dst_mon].visible_workspace;
                            let dst_root = self.workspaces[dst_ws].root_tiling;
                            let insert_idx = (dir.is_positive()
                                && self.containers[dst_root].orientation == dir.orientation())
                            .then_some(0);
                            let follow = self.global_focus.window == Some(win);
                            let _ = self.set_window_placement(
                                win,
                                WindowPlacement::Tiling { parent: dst_root },
                                insert_idx,
                                MruPolicy::PromoteToFront,
                            );
                            if follow {
                                let _ = self.focus_window(win, false);
                            }
                            self.gc_and_sync_workspaces();
                            return Ok(true);
                        }
                    }

                    match options.boundaries_action {
                        MoveBoundariesAction::Stop => return Ok(false),
                        MoveBoundariesAction::Fail => return Err(CommandError::HitBoundary),
                        MoveBoundariesAction::CreateImplicitContainer => {
                            let inhabited_count = self.containers[proposed]
                                .children
                                .iter()
                                .filter(|&&ch| self.is_child_inhabited(ch))
                                .count();
                            let same_orient =
                                self.containers[proposed].orientation == dir.orientation();
                            let is_accordion =
                                self.containers[proposed].layout == LayoutKind::Accordion;
                            if inhabited_count > 1 && (!same_orient || is_accordion) {
                                self.wrap_root_children_and_place_window(proposed, win, dir);
                                return Ok(true);
                            }
                            if inhabited_count == 1 && !same_orient {
                                self.containers[proposed].layout = LayoutKind::Tiles;
                                self.change_container_orientation(proposed, dir.orientation());
                                return Ok(true);
                            }
                            return Ok(false);
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    fn wrap_root_children_and_place_window(
        &mut self,
        root: ContainerKey,
        win: WindowKey,
        dir: CardinalDirection,
    ) {
        let root_orient = self.containers[root].orientation;
        let root_layout = self.containers[root].layout;
        let _ = self.detach_tiling_child(TilingChild::Window(win));
        let remaining: SmallVec<[TilingChild; 8]> = self.containers[root].children.clone();
        let remaining_mru: SmallVec<[TilingChild; 8]> = self.containers[root].mru_order.clone();
        self.containers[root].children.clear();
        self.containers[root].mru_order.clear();

        // Upstream `MoveCommand.swift:147`: newly wrapped outer root ALWAYS forces `LayoutKind::Tiles`.
        self.containers[root].layout = LayoutKind::Tiles;
        self.containers[root].orientation = dir.orientation();

        let wrapper = self.create_nested_container(
            root,
            0,
            root_orient,
            root_layout,
            1.0,
            MruPolicy::InsertAtBack,
        );
        for ch in remaining {
            self.attach_tiling_child_raw(wrapper, ch, None, MruPolicy::InsertAtBack);
        }
        if let Some(w_node) = self.containers.get_mut(wrapper) {
            w_node.mru_order = remaining_mru;
        }
        let insert_at = usize::from(dir.is_positive());
        self.windows[win].weight = 1.0;
        self.attach_tiling_child_raw(
            root,
            TilingChild::Window(win),
            Some(insert_at),
            MruPolicy::PromoteToFront,
        );
    }

    /// Swaps the focused tiling window with its directional neighbor in place.
    pub fn cmd_swap(&mut self, dir: CardinalDirection) -> Result<bool, CommandError> {
        let win_a = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        self.cmd_swap_on(win_a, SwapTarget::Direction(dir), SwapOptions::default())
    }

    /// Swaps explicit tiling window `win_a` with cardinal or DFS neighbor (`SwapCommand.swift`,
    /// `C6.2`, `H6`) without mutating `global_focus` unless `options.swap_focus` is `true`.
    pub fn cmd_swap_on(
        &mut self,
        win_a: WindowKey,
        target: SwapTarget,
        options: SwapOptions,
    ) -> Result<bool, CommandError> {
        if !self.windows.contains_key(win_a) {
            return Err(CommandError::NoFocusedWindow);
        }
        if !matches!(
            self.windows[win_a].placement,
            WindowPlacement::Tiling { .. }
        ) {
            return Err(CommandError::UnsupportedForPlacement);
        }
        let ws = self
            .window_workspace(win_a)
            .ok_or(CommandError::UnsupportedForPlacement)?;
        let win_b = self.resolve_swap_partner(win_a, ws, target, options.wrap_around)?;

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();
        if win_a != win_b {
            self.swap_tiling_slots(win_a, win_b)?;
            self.promote_window_mru(win_a);
        }
        if options.swap_focus {
            let _ = self.focus_window(win_b, false);
        }
        self.finalize_command();
        Ok(true)
    }

    fn resolve_swap_partner(
        &self,
        win_a: WindowKey,
        ws: WorkspaceKey,
        target: SwapTarget,
        wrap_around: bool,
    ) -> Result<WindowKey, CommandError> {
        let root = self.workspaces[ws].root_tiling;
        match target {
            SwapTarget::Direction(dir) => {
                if let Some((parent, _, neighbor_idx)) = self
                    .closest_parent_with_inhabited_in_direction(
                        TilingChild::Window(win_a),
                        dir,
                        None,
                    )
                {
                    let neighbor = self.containers[parent].children[neighbor_idx];
                    self.find_inhabited_leaf_snapped_to(neighbor, dir.opposite())
                        .ok_or(CommandError::HitBoundary)
                } else if wrap_around {
                    self.find_inhabited_leaf_snapped_to(
                        TilingChild::Container(root),
                        dir.opposite(),
                    )
                    .ok_or(CommandError::HitBoundary)
                } else {
                    Err(CommandError::HitBoundary)
                }
            }
            SwapTarget::DfsNext | SwapTarget::DfsPrev => {
                let mut leaves = Vec::new();
                self.collect_inhabited_tiling_leaves_dfs(root, &mut leaves);
                let cur_idx = leaves
                    .iter()
                    .position(|&w| w == win_a)
                    .ok_or(CommandError::UnsupportedForPlacement)?;
                let target_idx = match target {
                    SwapTarget::DfsNext if cur_idx + 1 < leaves.len() => cur_idx + 1,
                    SwapTarget::DfsPrev if cur_idx > 0 => cur_idx - 1,
                    SwapTarget::DfsNext if wrap_around => 0,
                    SwapTarget::DfsPrev if wrap_around => leaves.len() - 1,
                    _ => return Err(CommandError::HitBoundary),
                };
                Ok(leaves[target_idx])
            }
        }
    }

    fn swap_tiling_slots(
        &mut self,
        win_a: WindowKey,
        win_b: WindowKey,
    ) -> Result<(), CommandError> {
        let (WindowPlacement::Tiling { parent: p_a }, WindowPlacement::Tiling { parent: p_b }) =
            (self.windows[win_a].placement, self.windows[win_b].placement)
        else {
            return Err(CommandError::UnsupportedForPlacement);
        };
        let idx_a = self.containers[p_a]
            .children
            .iter()
            .position(|&c| c == TilingChild::Window(win_a));
        let idx_b = self.containers[p_b]
            .children
            .iter()
            .position(|&c| c == TilingChild::Window(win_b));
        let (Some(ia), Some(ib)) = (idx_a, idx_b) else {
            return Err(CommandError::UnsupportedForPlacement);
        };

        let w_a = self.windows[win_a].weight;
        let w_b = self.windows[win_b].weight;
        self.windows[win_a].weight = w_b;
        self.windows[win_b].weight = w_a;

        if p_a == p_b {
            self.containers[p_a].children.swap(ia, ib);
        } else {
            self.containers[p_a].children[ia] = TilingChild::Window(win_b);
            self.containers[p_b].children[ib] = TilingChild::Window(win_a);
            if let Some(slot) = self.containers[p_a]
                .mru_order
                .iter_mut()
                .find(|c| **c == TilingChild::Window(win_a))
            {
                *slot = TilingChild::Window(win_b);
            }
            if let Some(slot) = self.containers[p_b]
                .mru_order
                .iter_mut()
                .find(|c| **c == TilingChild::Window(win_b))
            {
                *slot = TilingChild::Window(win_a);
            }
            self.windows[win_a].placement = WindowPlacement::Tiling { parent: p_b };
            self.windows[win_b].placement = WindowPlacement::Tiling { parent: p_a };
        }
        Ok(())
    }

    fn find_inhabited_leaf_snapped_to(
        &self,
        mut child: TilingChild,
        snapped_to: CardinalDirection,
    ) -> Option<WindowKey> {
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            match child {
                TilingChild::Window(wk) => {
                    return self
                        .windows
                        .get(wk)
                        .is_some_and(crate::world::WindowNode::is_focusable_inhabited)
                        .then_some(wk);
                }
                TilingChild::Container(ck) => {
                    let c = self.containers.get(ck)?;
                    let next = if c.orientation == snapped_to.orientation() {
                        if snapped_to.is_positive() {
                            c.children
                                .iter()
                                .rev()
                                .copied()
                                .find(|&ch| self.is_child_inhabited(ch))
                        } else {
                            c.children
                                .iter()
                                .copied()
                                .find(|&ch| self.is_child_inhabited(ch))
                        }
                    } else {
                        c.mru_order
                            .iter()
                            .copied()
                            .find(|&ch| self.is_child_inhabited(ch))
                            .or_else(|| {
                                c.children
                                    .iter()
                                    .copied()
                                    .find(|&ch| self.is_child_inhabited(ch))
                            })
                    }?;
                    child = next;
                }
            }
        }
        None
    }

    fn collect_inhabited_tiling_leaves_dfs(
        &self,
        container: ContainerKey,
        out: &mut Vec<WindowKey>,
    ) {
        if let Some(c) = self.containers.get(container) {
            for &ch in &c.children {
                match ch {
                    TilingChild::Window(wk) => {
                        if self
                            .windows
                            .get(wk)
                            .is_some_and(crate::world::WindowNode::is_focusable_inhabited)
                        {
                            out.push(wk);
                        }
                    }
                    TilingChild::Container(sub) => {
                        self.collect_inhabited_tiling_leaves_dfs(sub, out);
                    }
                }
            }
        }
    }

    /// Executes `layout <targets...>` on the focused window (`LayoutCommand.swift`).
    pub fn cmd_layout(&mut self, targets: &[LayoutToggleTarget]) -> Result<bool, CommandError> {
        let ws = self.global_focus.workspace;
        let win = self.global_focus.window;
        if win.is_none() {
            return Err(CommandError::NoFocusedWindow);
        }
        self.cmd_layout_on(ws, win, false, targets)
    }

    /// Executes `layout [--root] [--workspace <ws> | --window-id <id>] <targets...>` matching
    /// upstream `LayoutCommand.swift:19-128` without mutating `global_focus` (`C6.3`, `H6`).
    pub fn cmd_layout_on(
        &mut self,
        target_ws: WorkspaceKey,
        target_win: Option<WindowKey>,
        root_only: bool,
        targets: &[LayoutToggleTarget],
    ) -> Result<bool, CommandError> {
        use LayoutToggleTarget::{HAccordion, VAccordion};

        if targets.is_empty() || !self.workspaces.contains_key(target_ws) {
            return Ok(false);
        }
        let subject = self.resolve_layout_subject(target_ws, target_win, root_only)?;
        let container_state = match subject {
            LayoutSubject::Floating { .. } => None,
            LayoutSubject::TilingContainer { container, .. } => {
                let c = &self.containers[container];
                Some((container, c.layout, c.orientation))
            }
        };

        let subject_ws = match subject {
            LayoutSubject::Floating { ws, .. } | LayoutSubject::TilingContainer { ws, .. } => ws,
        };
        // When entering accordion from nested tiles via `h_accordion v_accordion` (either order),
        // resolve the orientation via `default_accordion_orientation` so `Auto` follows the
        // sub-tile's aspect ratio while keeping ancestors fixed (`TDD.md §1.3`).
        let target = match (container_state, targets) {
            (
                Some((key, LayoutKind::Tiles, _)),
                [HAccordion, VAccordion] | [VAccordion, HAccordion],
            ) if self.settings.opposite_orientation
                && matches!(self.containers[key].parent, ContainerParent::Container(_)) =>
            {
                match self.resolve_accordion_orientation(key, subject_ws) {
                    Orientation::Horizontal => HAccordion,
                    Orientation::Vertical => VAccordion,
                }
            }
            _ => targets
                .iter()
                .copied()
                .find(|&t| !matches_layout_target(container_state, t))
                .unwrap_or(targets[0]),
        };
        if matches_layout_target(container_state, target) {
            self.finalize_command();
            return Ok(false);
        }

        if container_state.is_none()
            && !matches!(
                target,
                LayoutToggleTarget::Tiling | LayoutToggleTarget::Floating
            )
        {
            return Err(CommandError::UnsupportedForPlacement);
        }

        self.apply_resolved_layout_target(subject, container_state, target)?;
        self.finalize_command();
        Ok(true)
    }

    fn resolve_layout_subject(
        &self,
        target_ws: WorkspaceKey,
        target_win: Option<WindowKey>,
        root_only: bool,
    ) -> Result<LayoutSubject, CommandError> {
        if root_only {
            return Ok(LayoutSubject::TilingContainer {
                container: self.workspaces[target_ws].root_tiling,
                win: None,
                ws: target_ws,
            });
        }
        let Some(win) = target_win else {
            return Ok(LayoutSubject::TilingContainer {
                container: self.workspaces[target_ws].root_tiling,
                win: None,
                ws: target_ws,
            });
        };
        let win_node = self.windows.get(win).ok_or(CommandError::NoFocusedWindow)?;
        match win_node.placement {
            WindowPlacement::Floating { workspace } => {
                Ok(LayoutSubject::Floating { win, ws: workspace })
            }
            WindowPlacement::Tiling { .. } => {
                let (parent, _) = self
                    .nearest_alive_tiling_parent(TilingChild::Window(win))
                    .ok_or(CommandError::UnsupportedForPlacement)?;
                let ws = self.window_workspace(win).unwrap_or(target_ws);
                Ok(LayoutSubject::TilingContainer {
                    container: parent,
                    win: Some(win),
                    ws,
                })
            }
            WindowPlacement::NativeFullscreen { .. }
            | WindowPlacement::NativeHiddenApp { .. }
            | WindowPlacement::NativeMinimized { .. }
            | WindowPlacement::Popup => Err(CommandError::UnsupportedForPlacement),
        }
    }

    fn apply_resolved_layout_target(
        &mut self,
        subject: LayoutSubject,
        container_state: Option<(ContainerKey, LayoutKind, Orientation)>,
        target: LayoutToggleTarget,
    ) -> Result<(), CommandError> {
        match target {
            LayoutToggleTarget::Floating => {
                let LayoutSubject::TilingContainer {
                    win: Some(win), ws, ..
                } = subject
                else {
                    return Err(CommandError::NoFocusedWindow);
                };
                self.reset_closed_windows_cache();
                self.clear_last_closed_origin();
                let _ = self.set_window_placement(
                    win,
                    WindowPlacement::Floating { workspace: ws },
                    None,
                    MruPolicy::PromoteToFront,
                );
                if self.global_focus.window == Some(win) {
                    self.promote_window_mru(win);
                }
            }
            LayoutToggleTarget::Tiling => {
                let LayoutSubject::Floating { win, ws } = subject else {
                    return Err(CommandError::NoFocusedWindow);
                };
                self.reset_closed_windows_cache();
                self.clear_last_closed_origin();
                let root = self.workspaces[ws].root_tiling;
                let _ = self.set_window_placement(
                    win,
                    WindowPlacement::Tiling { parent: root },
                    None,
                    MruPolicy::PromoteToFront,
                );
                if self.global_focus.window == Some(win) {
                    self.promote_window_mru(win);
                }
            }
            _ => {
                let Some((parent, _, _)) = container_state else {
                    return Err(CommandError::UnsupportedForPlacement);
                };
                let ws = match subject {
                    LayoutSubject::TilingContainer { ws, .. } => ws,
                    LayoutSubject::Floating { ws, .. } => ws,
                };
                self.reset_closed_windows_cache();
                self.clear_last_closed_origin();
                self.apply_container_layout_target(parent, ws, target);
                if let LayoutSubject::TilingContainer { win: Some(win), .. } = subject
                    && self.global_focus.window == Some(win)
                {
                    self.promote_window_mru(win);
                }
            }
        }
        Ok(())
    }

    fn resolve_accordion_orientation(
        &mut self,
        container: ContainerKey,
        ws: WorkspaceKey,
    ) -> Orientation {
        let fallback = self
            .containers
            .get(container)
            .map_or(Orientation::Horizontal, |c| c.orientation);
        match self.settings.default_accordion_orientation {
            crate::world::DefaultAccordionOrientation::Horizontal => Orientation::Horizontal,
            crate::world::DefaultAccordionOrientation::Vertical => Orientation::Vertical,
            crate::world::DefaultAccordionOrientation::Inherit => fallback,
            crate::world::DefaultAccordionOrientation::Auto => {
                self.ensure_virtual_rects_fresh(ws);
                let positive = |r: &aero_platform::Rect| r.width > 0 && r.height > 0;
                let rect = self
                    .containers
                    .get(container)
                    .and_then(|c| {
                        c.last_virtual_rect
                            .filter(positive)
                            .or_else(|| c.last_physical_rect.filter(positive))
                    })
                    .or_else(|| {
                        self.workspaces
                            .get(ws)
                            .and_then(|w| self.monitors.get(w.monitor))
                            .map(|m| m.info.work_area)
                            .filter(positive)
                    });
                rect.map_or(fallback, |r| {
                    crate::world::DefaultRootOrientation::Auto.resolve_for_rect(r)
                })
            }
        }
    }

    fn apply_container_layout_target(
        &mut self,
        parent: ContainerKey,
        ws: WorkspaceKey,
        target: LayoutToggleTarget,
    ) {
        match target {
            LayoutToggleTarget::Tiles => {
                self.containers[parent].layout = LayoutKind::Tiles;
            }
            LayoutToggleTarget::Accordion => {
                let target_orient = self.resolve_accordion_orientation(parent, ws);
                self.containers[parent].layout = LayoutKind::Accordion;
                if self.containers[parent].orientation != target_orient {
                    self.change_container_orientation(parent, target_orient);
                }
            }
            LayoutToggleTarget::Horizontal => {
                self.change_container_orientation(parent, Orientation::Horizontal);
            }
            LayoutToggleTarget::Vertical => {
                self.change_container_orientation(parent, Orientation::Vertical);
            }
            LayoutToggleTarget::HTiles => {
                self.containers[parent].layout = LayoutKind::Tiles;
                self.change_container_orientation(parent, Orientation::Horizontal);
            }
            LayoutToggleTarget::VTiles => {
                self.containers[parent].layout = LayoutKind::Tiles;
                self.change_container_orientation(parent, Orientation::Vertical);
            }
            LayoutToggleTarget::HAccordion => {
                self.containers[parent].layout = LayoutKind::Accordion;
                self.change_container_orientation(parent, Orientation::Horizontal);
            }
            LayoutToggleTarget::VAccordion => {
                self.containers[parent].layout = LayoutKind::Accordion;
                self.change_container_orientation(parent, Orientation::Vertical);
            }
            LayoutToggleTarget::Tiling | LayoutToggleTarget::Floating => {}
        }
    }

    /// Executes `split <horizontal|vertical|opposite>` on the focused window.
    pub fn cmd_split(&mut self, split: SplitOrientation) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        self.cmd_split_on(win, split)
    }

    /// Executes `split <horizontal|vertical|opposite>` on explicit window `win` without mutating
    /// `global_focus` (`SplitCommand.swift`, `M1`, `H6`).
    pub fn cmd_split_on(
        &mut self,
        win: WindowKey,
        split: SplitOrientation,
    ) -> Result<bool, CommandError> {
        if self.settings.flatten_containers {
            return Err(CommandError::SplitForbiddenWhenFlattenEnabled);
        }
        if !self.windows.contains_key(win) {
            return Err(CommandError::NoFocusedWindow);
        }
        let Some((parent, idx)) = self.nearest_alive_tiling_parent(TilingChild::Window(win)) else {
            return Err(CommandError::UnsupportedForPlacement);
        };

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let target_orient = match split {
            SplitOrientation::Horizontal => Orientation::Horizontal,
            SplitOrientation::Vertical => Orientation::Vertical,
            SplitOrientation::Opposite => self.containers[parent].orientation.opposite(),
        };

        let inhabited_count = self.containers[parent]
            .children
            .iter()
            .filter(|&&ch| self.is_child_inhabited(ch))
            .count();
        if inhabited_count <= 1 {
            self.change_container_orientation(parent, target_orient);
        } else {
            let old_weight = self.windows[win].weight;
            let _ = self.detach_tiling_child(TilingChild::Window(win));

            let new_c = self.create_nested_container(
                parent,
                idx,
                target_orient,
                LayoutKind::Tiles,
                old_weight,
                MruPolicy::PromoteToFront,
            );
            self.windows[win].weight = 1.0;
            self.attach_tiling_child_raw(
                new_c,
                TilingChild::Window(win),
                Some(0),
                MruPolicy::PromoteToFront,
            );
        }

        if self.global_focus.window == Some(win) {
            self.promote_window_mru(win);
        }
        self.finalize_command();
        Ok(true)
    }

    /// Executes `join-with <left|down|up|right>` on the focused window.
    pub fn cmd_join_with(&mut self, dir: CardinalDirection) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        self.cmd_join_with_on(win, dir)
    }

    /// Executes `join-with <left|down|up|right>` on explicit window `win` without mutating
    /// `global_focus` (`JoinWithCommand.swift`, `M1`, `H6`).
    pub fn cmd_join_with_on(
        &mut self,
        win: WindowKey,
        dir: CardinalDirection,
    ) -> Result<bool, CommandError> {
        if !self.windows.contains_key(win) {
            return Err(CommandError::NoFocusedWindow);
        }
        let Some((parent, _, neighbor_idx)) =
            self.closest_parent_with_inhabited_in_direction(TilingChild::Window(win), dir, None)
        else {
            return Err(CommandError::HitBoundary);
        };

        let join_with_target = self.containers[parent].children[neighbor_idx];
        let Some(resolved) = self.resolved_through_must_be_flattened(join_with_target) else {
            return Err(CommandError::HitBoundary);
        };

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let moved = match resolved {
            TilingChild::Container(target_c) => self.deep_move_in(win, target_c, dir),
            TilingChild::Window(_) => {
                let prev_weight = self.tiling_child_weight(join_with_target);
                let Some((_, insert_idx)) = self.detach_tiling_child(join_with_target) else {
                    return Err(CommandError::HitBoundary);
                };
                let sub_orient = self.containers[parent].orientation.opposite();
                let new_parent = self.create_nested_container(
                    parent,
                    insert_idx,
                    sub_orient,
                    LayoutKind::Tiles,
                    prev_weight,
                    MruPolicy::PromoteToFront,
                );
                let _ = self.detach_tiling_child(TilingChild::Window(win));

                self.set_tiling_child_weight(join_with_target, 1.0);
                self.attach_tiling_child_raw(
                    new_parent,
                    join_with_target,
                    Some(0),
                    MruPolicy::InsertAtBack,
                );
                self.windows[win].weight = self.compute_auto_weight(new_parent);
                let win_idx = usize::from(!dir.is_positive());
                self.attach_tiling_child_raw(
                    new_parent,
                    TilingChild::Window(win),
                    Some(win_idx),
                    MruPolicy::PromoteToFront,
                );
                true
            }
        };

        if self.global_focus.window == Some(win) {
            self.promote_window_mru(win);
        }
        self.finalize_command();
        Ok(moved)
    }

    /// Executes `flatten-workspace-tree` moving every tiling window directly under `root_tiling`
    /// in DFS order.
    pub fn cmd_flatten_workspace_tree(&mut self, ws: WorkspaceKey) -> bool {
        let Some(root) = self.workspaces.get(ws).map(|w| w.root_tiling) else {
            return false;
        };
        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let mut windows_dfs = Vec::new();
        let mut subcontainers = Vec::new();
        self.collect_tiling_dfs_for_flatten(root, true, &mut windows_dfs, &mut subcontainers);

        let existing_mru = self.workspaces[ws].mru_windows.clone();
        if let Some(root_node) = self.containers.get_mut(root) {
            root_node.children.clear();
            root_node.mru_order.clear();
        }
        for ck in subcontainers {
            self.containers.remove(ck);
        }
        for wk in windows_dfs {
            self.windows[wk].weight = 1.0;
            self.attach_tiling_child_raw(
                root,
                TilingChild::Window(wk),
                None,
                MruPolicy::InsertAtBack,
            );
        }
        // Restore relative MRU ordering from `ws.mru_windows`.
        if let Some(root_node) = self.containers.get_mut(root) {
            let mut ordered: SmallVec<[TilingChild; 8]> = SmallVec::new();
            for &wk in &existing_mru {
                let ch = TilingChild::Window(wk);
                if root_node.children.contains(&ch) && !ordered.contains(&ch) {
                    ordered.push(ch);
                }
            }
            for &ch in &root_node.children {
                if !ordered.contains(&ch) {
                    ordered.push(ch);
                }
            }
            root_node.mru_order = ordered;
        }

        self.finalize_command();
        true
    }

    fn collect_tiling_dfs_for_flatten(
        &self,
        container: ContainerKey,
        is_root: bool,
        windows_out: &mut Vec<WindowKey>,
        subcontainers_out: &mut Vec<ContainerKey>,
    ) {
        if !is_root {
            subcontainers_out.push(container);
        }
        if let Some(c) = self.containers.get(container) {
            for &ch in &c.children {
                match ch {
                    TilingChild::Window(wk) => windows_out.push(wk),
                    TilingChild::Container(sub) => {
                        self.collect_tiling_dfs_for_flatten(
                            sub,
                            false,
                            windows_out,
                            subcontainers_out,
                        );
                    }
                }
            }
        }
    }

    /// Executes `balance-sizes` on `ws` and relayouts.
    pub fn cmd_balance_sizes(&mut self, ws: WorkspaceKey) {
        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();
        self.balance_sizes(ws);
        self.finalize_command();
    }

    /// Adjusts runtime inner and/or outer gaps across uniform or per-monitor gap configs.
    ///
    /// Returns `true` iff at least one effective gap value changed (normalizing negative TOML
    /// gaps to `0` and snapping values `> MAX_RUNTIME_GAP_PX` to `MAX_RUNTIME_GAP_PX`).
    pub fn cmd_gaps(&mut self, target: GapsTarget, mode: ResizeMode) -> bool {
        let mut changed = false;
        let apply_field = |slot: &mut i32| -> bool {
            let (next, c) = adjust_gap(*slot, mode);
            if c {
                *slot = next;
            }
            c
        };
        let apply = |gap: &mut crate::world::GapConfig| {
            let mut local_changed = false;
            if target.includes_inner_horizontal() {
                local_changed |= apply_field(&mut gap.inner_horizontal);
            }
            if target.includes_inner_vertical() {
                local_changed |= apply_field(&mut gap.inner_vertical);
            }
            if target.includes_outer() {
                local_changed |= apply_field(&mut gap.outer_left);
                local_changed |= apply_field(&mut gap.outer_right);
                local_changed |= apply_field(&mut gap.outer_top);
                local_changed |= apply_field(&mut gap.outer_bottom);
            }
            local_changed
        };
        if self.settings.monitor_gaps.is_empty() {
            changed |= apply(&mut self.settings.gaps);
        } else {
            for gap in &mut self.settings.monitor_gaps {
                changed |= apply(gap);
            }
        }
        if changed {
            for ws in self.workspaces.values_mut() {
                ws.layout_dirty = true;
            }
            self.finalize_command();
        }
        changed
    }

    /// Collects platform handles of visible tiled windows whose geometry can be affected by `target`.
    ///
    /// For `All` / `Outer`, includes every visible tiled window except `fullscreen --no-outer-gaps`.
    /// For inner-only targets, restricts to non-fullscreen windows inside or nested beneath
    /// multi-child `.tiles` containers matching the target orientation.
    pub fn visible_affected_tile_handles(
        &self,
        target: GapsTarget,
    ) -> Vec<aero_platform::PlatformWindowHandle> {
        let outer = target.includes_outer();
        let mut out = Vec::new();
        for &mk in &self.monitor_order {
            let Some(mon) = self.monitors.get(mk) else {
                continue;
            };
            let Some(ws) = self.workspaces.get(mon.visible_workspace) else {
                continue;
            };
            let mut stack = vec![(ws.root_tiling, outer)];
            while let Some((ck, ancestor_affected)) = stack.pop() {
                let Some(container) = self.containers.get(ck) else {
                    continue;
                };
                let axis_affected = match target {
                    GapsTarget::All | GapsTarget::Inner | GapsTarget::Outer => true,
                    GapsTarget::InnerHorizontal => container.orientation == Orientation::Horizontal,
                    GapsTarget::InnerVertical => container.orientation == Orientation::Vertical,
                };
                let inhabited_children: SmallVec<[TilingChild; 8]> = container
                    .children
                    .iter()
                    .copied()
                    .filter(|&ch| self.is_child_inhabited(ch))
                    .collect();
                let is_multi_tiles =
                    container.layout == LayoutKind::Tiles && inhabited_children.len() > 1;
                let children_affected = ancestor_affected || (axis_affected && is_multi_tiles);
                for ch in inhabited_children {
                    match ch {
                        TilingChild::Window(wk) if children_affected => {
                            if let Some(win) = self.windows.get(wk) {
                                let fs_affected = outer && !win.no_outer_gaps_in_fullscreen;
                                if (!win.is_fullscreen || fs_affected)
                                    && let Some(h) = win.platform_handle()
                                {
                                    out.push(h);
                                }
                            }
                        }
                        TilingChild::Container(sub) => stack.push((sub, children_affected)),
                        TilingChild::Window(_) => {}
                    }
                }
            }
        }
        out
    }

    /// Executes `resize` on the focused window and relayouts.
    pub fn cmd_resize(
        &mut self,
        dimension: ResizeDimension,
        mode: ResizeMode,
    ) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        self.cmd_resize_on(win, dimension, mode)
    }

    /// Executes `resize` on explicit window `win` without mutating `global_focus`
    /// (`ResizeCommand.swift`, `M1`, `H6`).
    pub fn cmd_resize_on(
        &mut self,
        win: WindowKey,
        dimension: ResizeDimension,
        mode: ResizeMode,
    ) -> Result<bool, CommandError> {
        if !self.windows.contains_key(win) {
            return Err(CommandError::NoFocusedWindow);
        }
        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();
        let changed = self.resize_window(win, dimension, mode);
        self.finalize_command();
        if !changed {
            return Err(CommandError::UnsupportedForPlacement);
        }
        Ok(true)
    }

    /// Executes WM `fullscreen` (`on | off | toggle`, `--no-outer-gaps`) on the focused window,
    /// returning `Ok(changed)` (`C6.1`).
    pub fn cmd_fullscreen(
        &mut self,
        mode: ToggleMode,
        no_outer_gaps: bool,
    ) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        self.cmd_fullscreen_on(win, mode, no_outer_gaps)
    }

    /// Executes WM `fullscreen` on explicit window `win` without mutating `global_focus`,
    /// returning `Ok(next_state != prev_state)` (`FullscreenCommand.swift`, `C6.1`, `H6`).
    pub fn cmd_fullscreen_on(
        &mut self,
        win: WindowKey,
        mode: ToggleMode,
        no_outer_gaps: bool,
    ) -> Result<bool, CommandError> {
        if !self.windows.contains_key(win) {
            return Err(CommandError::NoFocusedWindow);
        }
        self.clear_last_closed_origin();

        let prev_state = self.windows[win].is_fullscreen;
        let next_state = match mode {
            ToggleMode::On => true,
            ToggleMode::Off => false,
            ToggleMode::Toggle => !prev_state,
        };
        let changed = next_state != prev_state;
        if changed {
            self.windows[win].is_fullscreen = next_state;
            self.windows[win].no_outer_gaps_in_fullscreen = next_state && no_outer_gaps;
            self.promote_window_mru(win);
            self.finalize_command();
        }
        Ok(changed)
    }

    /// Executes `workspace <name>` (instantiating if missing, switching focus, running GC).
    pub fn cmd_workspace(&mut self, name: &LogicalWorkspaceName) -> WorkspaceKey {
        self.clear_last_closed_origin();
        let default_mon = self.resolve_assigned_monitor_for_name(name);
        let ws = self.ensure_workspace_on_monitor(name, default_mon);
        let _ = self.focus_workspace(ws);
        self.gc_and_sync_workspaces();
        self.finalize_command();
        ws
    }

    /// Executes `workspace-back-and-forth`.
    pub fn cmd_workspace_back_and_forth(&mut self) -> Result<WorkspaceKey, CommandError> {
        let prev = self
            .prev_focused_workspace
            .filter(|&w| self.workspaces.contains_key(w) && w != self.global_focus.workspace)
            .ok_or(CommandError::NoPreviousWorkspace)?;
        self.clear_last_closed_origin();
        let _ = self.focus_workspace(prev);
        self.gc_and_sync_workspaces();
        self.finalize_command();
        Ok(prev)
    }

    /// Executes `summon-workspace <name>` (reparenting `<name>` onto focused monitor and focusing;
    /// rejects force-assigned workspaces pinned to a different monitor, `SummonWorkspaceCommand.swift:29`).
    pub fn cmd_summon_workspace(
        &mut self,
        name: &LogicalWorkspaceName,
    ) -> Result<WorkspaceKey, CommandError> {
        let focused_mon = self.workspaces[self.global_focus.workspace].monitor;
        if let Some(&forced_idx) = self.settings.force_assigned_workspaces.get(name) {
            let forced_mon = self.monitor_key_at_index_or_primary(forced_idx);
            if forced_mon != focused_mon {
                return Err(CommandError::WorkspaceForceAssigned);
            }
        }
        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();
        let ws = self.ensure_workspace_on_monitor(name, focused_mon);
        self.reparent_workspace(ws, focused_mon);
        let _ = self.focus_workspace(ws);
        self.gc_and_sync_workspaces();
        self.finalize_command();
        Ok(ws)
    }

    /// Executes `move-node-to-workspace <name> [--focus-follows-window]` on the focused window.
    pub fn cmd_move_node_to_workspace(
        &mut self,
        name: &LogicalWorkspaceName,
        focus_follows_window: bool,
    ) -> Result<WorkspaceKey, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        self.cmd_move_node_to_workspace_on(win, name, focus_follows_window, None)
            .map(|(ws, _)| ws)
    }

    /// Executes `move-node-to-workspace` on explicit window `win` without mutating `global_focus`
    /// unless `focus_follows_window` is `true` (`MoveNodeToWorkspaceCommand.swift`, `M1`, `H6`).
    /// Returns `(dst_ws, moved)` where `moved` is `false` when `win` was already on `dst_ws`.
    pub fn cmd_move_node_to_workspace_on(
        &mut self,
        win: WindowKey,
        name: &LogicalWorkspaceName,
        focus_follows_window: bool,
        insert_index: Option<usize>,
    ) -> Result<(WorkspaceKey, bool), CommandError> {
        if !self.windows.contains_key(win) {
            return Err(CommandError::NoFocusedWindow);
        }
        let src_ws = self.window_workspace(win);
        let default_mon = self.resolve_assigned_monitor_for_name(name);
        let dst_ws = self.ensure_workspace_on_monitor(name, default_mon);
        if src_ws == Some(dst_ws) {
            return Ok((dst_ws, false));
        }

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let dst_root = self.workspaces[dst_ws].root_tiling;
        let new_placement = match self.windows[win].placement {
            WindowPlacement::Floating { .. }
            | WindowPlacement::NativeMinimized {
                restore_to: crate::RestorePlacement::Floating,
            } => WindowPlacement::Floating { workspace: dst_ws },
            WindowPlacement::NativeFullscreen { restore_to, .. } => {
                WindowPlacement::NativeFullscreen {
                    workspace: dst_ws,
                    restore_to,
                }
            }
            WindowPlacement::NativeHiddenApp { restore_to, .. } => {
                WindowPlacement::NativeHiddenApp {
                    workspace: dst_ws,
                    restore_to,
                }
            }
            WindowPlacement::Tiling { .. }
            | WindowPlacement::NativeMinimized { .. }
            | WindowPlacement::Popup => WindowPlacement::Tiling { parent: dst_root },
        };

        let _ =
            self.set_window_placement(win, new_placement, insert_index, MruPolicy::PromoteToFront);
        if focus_follows_window {
            let _ = self.focus_window(win, false);
        }

        self.gc_and_sync_workspaces();
        self.finalize_command();
        Ok((dst_ws, true))
    }

    /// Executes `move-workspace-to-monitor <target>` on the focused workspace.
    pub fn cmd_move_workspace_to_monitor(
        &mut self,
        target: MonitorTarget,
    ) -> Result<MonitorKey, CommandError> {
        let ws = self.global_focus.workspace;
        self.cmd_move_workspace_to_monitor_on(ws, target)
    }

    /// Executes `move-workspace-to-monitor <target>` on explicit workspace `ws` without corrupting
    /// `global_focus` or `prev_focused_workspace` when `ws` is not focused (`MoveWorkspaceToMonitorCommand.swift`, `H6`).
    pub fn cmd_move_workspace_to_monitor_on(
        &mut self,
        ws: WorkspaceKey,
        target: MonitorTarget,
    ) -> Result<MonitorKey, CommandError> {
        if !self.workspaces.contains_key(ws) {
            return Err(CommandError::MonitorNotFound);
        }
        let src_mon = self.workspaces[ws].monitor;
        let dst_mon = self
            .resolve_monitor_target(src_mon, target)
            .ok_or(CommandError::MonitorNotFound)?;
        let ws_name = self.workspaces[ws].name.clone();
        if let Some(&forced_idx) = self.settings.force_assigned_workspaces.get(&ws_name) {
            let forced_mon = self.monitor_key_at_index_or_primary(forced_idx);
            if forced_mon != dst_mon {
                return Err(CommandError::WorkspaceForceAssigned);
            }
        }
        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();
        if dst_mon != src_mon {
            let was_focused_ws = self.global_focus.workspace == ws;
            let focused_mon = self.workspaces[self.global_focus.workspace].monitor;
            self.reparent_workspace(ws, dst_mon);
            if was_focused_ws || dst_mon == focused_mon {
                let _ = self.focus_workspace(ws);
            } else if let Some(m) = self.monitors.get_mut(dst_mon)
                && m.visible_workspace != ws
            {
                m.prev_visible_workspace = Some(m.visible_workspace);
                m.visible_workspace = ws;
                m.workspace_mru.retain(|&w| w != ws);
                m.workspace_mru.insert(0, ws);
            }
            self.gc_and_sync_workspaces();
        }
        self.finalize_command();
        Ok(dst_mon)
    }

    /// Executes `focus-monitor <target>`.
    pub fn cmd_focus_monitor(&mut self, target: MonitorTarget) -> Result<MonitorKey, CommandError> {
        let src_mon = self.workspaces[self.global_focus.workspace].monitor;
        let dst_mon = self
            .resolve_monitor_target(src_mon, target)
            .ok_or(CommandError::MonitorNotFound)?;
        self.clear_last_closed_origin();
        let dst_ws = self.monitors[dst_mon].visible_workspace;
        let _ = self.focus_workspace(dst_ws);
        self.finalize_command();
        Ok(dst_mon)
    }

    fn resolve_monitor_target(
        &self,
        origin: MonitorKey,
        target: MonitorTarget,
    ) -> Option<MonitorKey> {
        let count = self.monitor_order.len();
        if count == 0 {
            return None;
        }
        match target {
            MonitorTarget::Index(idx) => self.monitor_order.get(idx).copied(),
            MonitorTarget::Direction { dir, wrap } => {
                find_monitor_in_direction(self, origin, dir, wrap)
            }
            MonitorTarget::Next { wrap } => {
                let pos = self.monitor_order.iter().position(|&m| m == origin)?;
                if pos + 1 < count {
                    Some(self.monitor_order[pos + 1])
                } else if wrap {
                    Some(self.monitor_order[0])
                } else {
                    None
                }
            }
            MonitorTarget::Prev { wrap } => {
                let pos = self.monitor_order.iter().position(|&m| m == origin)?;
                if pos > 0 {
                    Some(self.monitor_order[pos - 1])
                } else if wrap {
                    Some(self.monitor_order[count - 1])
                } else {
                    None
                }
            }
        }
    }
}
