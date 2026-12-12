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
    Tiling,
    Floating,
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

impl WorldState {
    fn finalize_command(&mut self) {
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
        if let Some(closed) = self.last_closed_origin {
            if closed.workspace == ws {
                if let Some(found) =
                    self.focus_from_closed_origin(closed, dir, options.ignore_floating)
                {
                    return Ok(self.focus_window(found, false));
                }
            }
        }

        let proj = FloatingFocusProjection::build(self, ws, options.ignore_floating);
        let wrap_ws_directly = options.boundaries == FocusBoundaries::Workspace
            && options.boundaries_action == FocusBoundariesAction::WrapAroundTheWorkspace;

        if let Some(ref p) = proj {
            if let Some(origin_win) = self.global_focus.window {
                if let Some(next) = p.find_directional_neighbor(origin_win, dir, wrap_ws_directly) {
                    return Ok(self.focus_window(next, false));
                }
            } else if wrap_ws_directly {
                if let Some(next) = p.wrap_around_workspace(dir) {
                    return Ok(self.focus_window(next, false));
                }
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
                    return Ok(false);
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
            FocusBoundariesAction::Stop
            | FocusBoundariesAction::WrapAroundTheWorkspace
            | FocusBoundariesAction::WrapAroundAllMonitors => Ok(false),
        }
    }

    fn focus_from_closed_origin(
        &self,
        closed: LastClosedOrigin,
        dir: CardinalDirection,
        ignore_floating: bool,
    ) -> Option<WindowKey> {
        // First try structural lookup from the closed tiling slot's parent container.
        if let Some(raw_parent) = closed.parent_container {
            if let Some(parent) = self.resolve_alive_container(raw_parent) {
                if let Some(p_node) = self.containers.get(parent) {
                    if p_node.orientation == dir.orientation() {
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
                                    TilingChild::Container(ck) => {
                                        self.most_recent_inhabited_tiling_window(ck)
                                    }
                                };
                            }
                        }
                    }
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
            return Ok(false);
        };
        let leaves = proj.dfs_leaves();
        if leaves.is_empty() {
            return Ok(false);
        }
        let cur_idx = self
            .global_focus
            .window
            .and_then(|w| leaves.iter().position(|&leaf| leaf == w));

        let next_idx = match (cur_idx, forward) {
            (None, true) => Some(0),
            (None, false) => Some(leaves.len() - 1),
            (Some(i), true) if i + 1 < leaves.len() => Some(i + 1),
            (Some(i), false) if i > 0 => Some(i - 1),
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

    /// Moves the focused tiling window in `dir` (reordering within parent, recursive `deep_move_in`
    /// into adjacent container, or `move_out` to nearest matching-orientation ancestor / implicit
    /// `.tiles` root wrapper, matching upstream `MoveCommand.swift`).
    pub fn cmd_move(&mut self, dir: CardinalDirection) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        if !matches!(self.windows[win].placement, WindowPlacement::Tiling { .. }) {
            return Ok(false);
        }

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let Some((parent, idx)) = self.nearest_alive_tiling_parent(TilingChild::Window(win)) else {
            return Ok(false);
        };
        let parent_orient = self.containers[parent].orientation;

        let moved = if parent_orient == dir.orientation() {
            if let Some(sib_idx) = self.inhabited_sibling_index(parent, idx, dir) {
                let raw_sibling = self.containers[parent].children[sib_idx];
                match self.resolved_through_must_be_flattened(raw_sibling) {
                    Some(TilingChild::Container(target_c)) => self.deep_move_in(win, target_c, dir),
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
                            true
                        } else {
                            false
                        }
                    }
                    None => self.move_out(win, dir),
                }
            } else {
                self.move_out(win, dir)
            }
        } else {
            self.move_out(win, dir)
        };

        self.promote_window_mru(win);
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
    /// ancestor whose orientation matches `dir.orientation()`, or wraps the root in a new implicit
    /// `.tiles` container.
    fn move_out(&mut self, win: WindowKey, dir: CardinalDirection) -> bool {
        let Some(WindowPlacement::Tiling {
            parent: mut proposed,
        }) = self.windows.get(win).map(|w| w.placement)
        else {
            return false;
        };

        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let Some(p_parent) = self.containers.get(proposed).map(|c| c.parent) else {
                return false;
            };
            match p_parent {
                ContainerParent::Container(gp) => {
                    let Some(gp_node) = self.containers.get(gp) else {
                        return false;
                    };
                    let gp_is_root = matches!(gp_node.parent, ContainerParent::Workspace(_));
                    let gp_alive = gp_is_root || gp_node.life_status == ContainerLifeStatus::Alive;
                    if gp_alive && gp_node.orientation == dir.orientation() {
                        let Some(own_idx) = gp_node
                            .children
                            .iter()
                            .position(|&c| c == TilingChild::Container(proposed))
                        else {
                            return false;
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
                        return true;
                    }
                    proposed = gp;
                }
                ContainerParent::Workspace(_) => {
                    // Hit workspace root: create implicit `.tiles` wrapper if root has > 1 inhabited child
                    // and orientation differs (matching `createImplicitContainerAndMoveWindow`).
                    let inhabited_count = self.containers[proposed]
                        .children
                        .iter()
                        .filter(|&&ch| self.is_child_inhabited(ch))
                        .count();
                    if inhabited_count > 1
                        && self.containers[proposed].orientation != dir.orientation()
                    {
                        self.wrap_root_children_and_place_window(proposed, win, dir);
                        return true;
                    }
                    return false;
                }
            }
        }
        false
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

    /// Swaps the focused tiling window with its directional neighbor in place (preserving parents,
    /// indices, weights, and MRU positions).
    pub fn cmd_swap(&mut self, dir: CardinalDirection) -> Result<bool, CommandError> {
        let win_a = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        let ws = self.global_focus.workspace;
        if !matches!(
            self.windows[win_a].placement,
            WindowPlacement::Tiling { .. }
        ) {
            return Ok(false);
        }
        self.ensure_virtual_rects_fresh(ws);
        let Some(proj) = FloatingFocusProjection::build(self, ws, true) else {
            return Ok(false);
        };
        let Some(win_b) = proj.find_directional_neighbor(win_a, dir, false) else {
            return Ok(false);
        };
        if win_a == win_b {
            return Ok(false);
        }
        let (WindowPlacement::Tiling { parent: p_a }, WindowPlacement::Tiling { parent: p_b }) =
            (self.windows[win_a].placement, self.windows[win_b].placement)
        else {
            return Ok(false);
        };

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let idx_a = self.containers[p_a]
            .children
            .iter()
            .position(|&c| c == TilingChild::Window(win_a));
        let idx_b = self.containers[p_b]
            .children
            .iter()
            .position(|&c| c == TilingChild::Window(win_b));
        let (Some(ia), Some(ib)) = (idx_a, idx_b) else {
            return Ok(false);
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

        self.promote_window_mru(win_a);
        self.finalize_command();
        Ok(true)
    }

    /// Executes `layout <targets...>` matching upstream `LayoutCommand.swift`:
    /// rejects unconventional placements (`NativeFullscreen`, `NativeMinimized`, `NativeHiddenApp`,
    /// `Popup`), rejects tiling-only specs (`tiles`/`accordion`/`horizontal`/`vertical`) on floating
    /// windows, and toggles to the first target differing from the current state.
    pub fn cmd_layout(&mut self, targets: &[LayoutToggleTarget]) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        let ws = self.global_focus.workspace;
        if targets.is_empty() {
            return Ok(false);
        }

        let placement = self.windows[win].placement;
        let is_floating = match placement {
            WindowPlacement::Floating { .. } => true,
            WindowPlacement::Tiling { .. } => false,
            WindowPlacement::NativeFullscreen { .. }
            | WindowPlacement::NativeHiddenApp { .. }
            | WindowPlacement::NativeMinimized { .. }
            | WindowPlacement::Popup => return Err(CommandError::UnsupportedForPlacement),
        };

        let current_parent_info = self
            .nearest_alive_tiling_parent(TilingChild::Window(win))
            .map(|(p, _)| (p, self.containers[p].layout, self.containers[p].orientation));

        let matches_target = |t: LayoutToggleTarget| match t {
            LayoutToggleTarget::Floating => is_floating,
            LayoutToggleTarget::Tiling => !is_floating,
            LayoutToggleTarget::Tiles => {
                !is_floating && current_parent_info.is_some_and(|(_, l, _)| l == LayoutKind::Tiles)
            }
            LayoutToggleTarget::Accordion => {
                !is_floating
                    && current_parent_info.is_some_and(|(_, l, _)| l == LayoutKind::Accordion)
            }
            LayoutToggleTarget::Horizontal => {
                !is_floating
                    && current_parent_info.is_some_and(|(_, _, o)| o == Orientation::Horizontal)
            }
            LayoutToggleTarget::Vertical => {
                !is_floating
                    && current_parent_info.is_some_and(|(_, _, o)| o == Orientation::Vertical)
            }
        };

        let target = targets
            .iter()
            .copied()
            .find(|&t| !matches_target(t))
            .unwrap_or(targets[0]);
        if matches_target(target) {
            self.finalize_command();
            return Ok(false);
        }

        // Upstream `LayoutCommand.swift:102-104`: tiling layout/orientation changes reject floating windows.
        if is_floating
            && matches!(
                target,
                LayoutToggleTarget::Tiles
                    | LayoutToggleTarget::Accordion
                    | LayoutToggleTarget::Horizontal
                    | LayoutToggleTarget::Vertical
            )
        {
            return Err(CommandError::UnsupportedForPlacement);
        }

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let tiling_parent = current_parent_info.map(|(p, _, _)| p);
        self.apply_layout_target(win, ws, tiling_parent, target);
        self.promote_window_mru(win);
        self.finalize_command();
        Ok(true)
    }

    fn apply_layout_target(
        &mut self,
        win: WindowKey,
        ws: WorkspaceKey,
        tiling_parent: Option<ContainerKey>,
        target: LayoutToggleTarget,
    ) {
        match target {
            LayoutToggleTarget::Floating => {
                let _ = self.set_window_placement(
                    win,
                    WindowPlacement::Floating { workspace: ws },
                    None,
                    MruPolicy::PromoteToFront,
                );
            }
            LayoutToggleTarget::Tiling => {
                let root = self.workspaces[ws].root_tiling;
                let _ = self.set_window_placement(
                    win,
                    WindowPlacement::Tiling { parent: root },
                    None,
                    MruPolicy::PromoteToFront,
                );
            }
            LayoutToggleTarget::Tiles => {
                if let Some(parent) = tiling_parent {
                    self.containers[parent].layout = LayoutKind::Tiles;
                }
            }
            LayoutToggleTarget::Accordion => {
                if let Some(parent) = tiling_parent {
                    self.containers[parent].layout = LayoutKind::Accordion;
                }
            }
            LayoutToggleTarget::Horizontal => {
                if let Some(parent) = tiling_parent {
                    self.change_container_orientation(parent, Orientation::Horizontal);
                }
            }
            LayoutToggleTarget::Vertical => {
                if let Some(parent) = tiling_parent {
                    self.change_container_orientation(parent, Orientation::Vertical);
                }
            }
        }
    }

    /// Executes `split <horizontal|vertical|opposite>` (rejected when `flatten_containers = true`
    /// matching upstream `SplitCommand.swift`). When the parent container has `<= 1` inhabited
    /// child, changes the parent's orientation in-place instead of creating a redundant nested
    /// wrapper (`SplitCommand.swift:27-29`).
    pub fn cmd_split(&mut self, split: SplitOrientation) -> Result<bool, CommandError> {
        if self.settings.flatten_containers {
            return Err(CommandError::SplitForbiddenWhenFlattenEnabled);
        }
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        let Some((parent, idx)) = self.nearest_alive_tiling_parent(TilingChild::Window(win)) else {
            return Ok(false);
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

        self.promote_window_mru(win);
        self.finalize_command();
        Ok(true)
    }

    /// Executes `join-with <left|down|up|right>` matching upstream `JoinWithCommand.swift`:
    /// climbs via `closest_parent_with_inhabited_in_direction`, resolves target through
    /// `MustBeFlattened`, calls `deep_move_in` when target is a container, or wraps target +
    /// focused window into a new opposite-orientation `.tiles` container.
    pub fn cmd_join_with(&mut self, dir: CardinalDirection) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        let Some((parent, _, neighbor_idx)) =
            self.closest_parent_with_inhabited_in_direction(TilingChild::Window(win), dir, None)
        else {
            return Ok(false);
        };

        let join_with_target = self.containers[parent].children[neighbor_idx];
        let Some(resolved) = self.resolved_through_must_be_flattened(join_with_target) else {
            return Ok(false);
        };

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let moved = match resolved {
            TilingChild::Container(target_c) => self.deep_move_in(win, target_c, dir),
            TilingChild::Window(_) => {
                let prev_weight = self.tiling_child_weight(join_with_target);
                let Some((_, insert_idx)) = self.detach_tiling_child(join_with_target) else {
                    return Ok(false);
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

        self.promote_window_mru(win);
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
        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();
        let changed = self.resize_window(win, dimension, mode);
        self.finalize_command();
        Ok(changed)
    }

    /// Executes WM `fullscreen` (`on | off | toggle`, `--no-outer-gaps`) enforcing `I9`.
    pub fn cmd_fullscreen(
        &mut self,
        mode: ToggleMode,
        no_outer_gaps: bool,
    ) -> Result<bool, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        self.clear_last_closed_origin();

        let next_state = match mode {
            ToggleMode::On => true,
            ToggleMode::Off => false,
            ToggleMode::Toggle => !self.windows[win].is_fullscreen,
        };
        self.windows[win].is_fullscreen = next_state;
        self.windows[win].no_outer_gaps_in_fullscreen = next_state && no_outer_gaps;
        self.promote_window_mru(win);
        self.finalize_command();
        Ok(next_state)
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

    /// Executes `move-node-to-workspace <name> [--focus-follows-window]`.
    pub fn cmd_move_node_to_workspace(
        &mut self,
        name: &LogicalWorkspaceName,
        focus_follows_window: bool,
    ) -> Result<WorkspaceKey, CommandError> {
        let win = self
            .global_focus
            .window
            .ok_or(CommandError::NoFocusedWindow)?;
        let src_ws = self.global_focus.workspace;
        let default_mon = self.resolve_assigned_monitor_for_name(name);
        let dst_ws = self.ensure_workspace_on_monitor(name, default_mon);
        if src_ws == dst_ws {
            return Ok(dst_ws);
        }

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();

        let dst_root = self.workspaces[dst_ws].root_tiling;
        let new_placement = match self.windows[win].placement {
            WindowPlacement::Floating { .. } => WindowPlacement::Floating { workspace: dst_ws },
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

        let _ = self.set_window_placement(win, new_placement, None, MruPolicy::PromoteToFront);
        if focus_follows_window {
            let _ = self.focus_window(win, false);
        }

        self.gc_and_sync_workspaces();
        self.finalize_command();
        Ok(dst_ws)
    }

    /// Executes `move-workspace-to-monitor <target>` (rejecting force-assigned workspaces pinned
    /// to another monitor, `MoveWorkspaceToMonitorCommand.swift:26-28`).
    pub fn cmd_move_workspace_to_monitor(
        &mut self,
        target: MonitorTarget,
    ) -> Result<MonitorKey, CommandError> {
        let ws = self.global_focus.workspace;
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
            self.reparent_workspace(ws, dst_mon);
            let _ = self.focus_workspace(ws);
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
