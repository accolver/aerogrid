//! Read-only `FloatingFocusProjection` and directional/DFS focus navigation (TDD.md §3.4).

use std::collections::HashMap;

use aero_platform::{Point, Rect};

use crate::world::{
    ContainerKey, ContainerLifeStatus, LayoutKind, MonitorKey, Orientation, TilingChild, WindowId,
    WindowKey, WorkspaceKey, WorldState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardinalDirection {
    Left,
    Down,
    Up,
    Right,
}

impl CardinalDirection {
    pub const fn orientation(self) -> Orientation {
        match self {
            Self::Left | Self::Right => Orientation::Horizontal,
            Self::Up | Self::Down => Orientation::Vertical,
        }
    }

    pub const fn is_positive(self) -> bool {
        matches!(self, Self::Right | Self::Down)
    }

    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Up => Self::Down,
            Self::Down => Self::Up,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusBoundaries {
    #[default]
    Workspace,
    AllMonitorsOuterFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusBoundariesAction {
    #[default]
    Stop,
    Fail,
    WrapAroundTheWorkspace,
    WrapAroundAllMonitors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FocusOptions {
    pub boundaries: FocusBoundaries,
    pub boundaries_action: FocusBoundariesAction,
    pub ignore_floating: bool,
}

#[derive(Debug, Clone, Copy)]
struct ProjectedFloat {
    window: WindowKey,
    id: WindowId,
    parent: ContainerKey,
    insert_idx: usize,
    unclamped_proj: i32,
}

/// Ephemeral read-only projection unifying tiling + floating windows for directional & DFS
/// navigation with exact upstream MRU parity and zero `WorldState` mutation (TDD.md §3.4).
#[derive(Debug, Clone)]
pub struct FloatingFocusProjection {
    pub workspace: WorkspaceKey,
    pub root: ContainerKey,
    children: HashMap<ContainerKey, Vec<TilingChild>>,
    mru: HashMap<ContainerKey, Vec<TilingChild>>,
    parent_of_window: HashMap<WindowKey, ContainerKey>,
    parent_of_container: HashMap<ContainerKey, ContainerKey>,
    orientation_of: HashMap<ContainerKey, Orientation>,
}

impl FloatingFocusProjection {
    /// Builds a read-only projection of `ws`. Callers should run
    /// `world.ensure_virtual_rects_fresh(ws)` beforehand so virtual rects are up-to-date.
    pub fn build(world: &WorldState, ws: WorkspaceKey, ignore_floating: bool) -> Option<Self> {
        let ws_node = world.workspaces().get(ws)?;
        let root = ws_node.root_tiling();
        let monitor_work_area = world
            .monitors()
            .get(ws_node.monitor())
            .map_or(Rect::new(0, 0, 1920, 1080), |m| m.info.work_area);
        let virtual_root = world
            .workspace_root_rects(ws)
            .map_or(monitor_work_area, |(vr, _, _)| vr);

        let mut proj = Self {
            workspace: ws,
            root,
            children: HashMap::new(),
            mru: HashMap::new(),
            parent_of_window: HashMap::new(),
            parent_of_container: HashMap::new(),
            orientation_of: HashMap::new(),
        };

        proj.populate_effective_tiling_tree(world, root);

        if !ignore_floating {
            proj.project_floating_windows(world, ws, virtual_root, monitor_work_area);
        }

        Some(proj)
    }

    fn populate_effective_tiling_tree(&mut self, world: &WorldState, container: ContainerKey) {
        let Some(c_node) = world.containers().get(container) else {
            return;
        };
        self.orientation_of.insert(container, c_node.orientation);

        let mut eff_children = Vec::new();
        for &ch in c_node.children() {
            if let Some(resolved) = resolve_inhabited_through_must_be_flattened(world, ch) {
                if !eff_children.contains(&resolved) {
                    eff_children.push(resolved);
                }
                match resolved {
                    TilingChild::Window(wk) => {
                        self.parent_of_window.insert(wk, container);
                    }
                    TilingChild::Container(sub_ck) => {
                        self.parent_of_container.insert(sub_ck, container);
                        self.populate_effective_tiling_tree(world, sub_ck);
                    }
                }
            }
        }

        let mut eff_mru = Vec::with_capacity(eff_children.len());
        for &ch in c_node.mru_order() {
            if let Some(resolved) = resolve_inhabited_through_must_be_flattened(world, ch) {
                if eff_children.contains(&resolved) && !eff_mru.contains(&resolved) {
                    eff_mru.push(resolved);
                }
            }
        }
        for &ch in &eff_children {
            if !eff_mru.contains(&ch) {
                eff_mru.push(ch);
            }
        }

        self.children.insert(container, eff_children);
        self.mru.insert(container, eff_mru);
    }

    fn project_floating_windows(
        &mut self,
        world: &WorldState,
        ws: WorkspaceKey,
        virtual_root: Rect,
        monitor_work_area: Rect,
    ) {
        let Some(ws_node) = world.workspaces().get(ws) else {
            return;
        };

        let mut projected: Vec<ProjectedFloat> = ws_node
            .floating_windows()
            .iter()
            .filter_map(|&fw| {
                self.compute_projected_float(world, fw, virtual_root, monitor_work_area)
            })
            .collect();

        // Sort descending by unclamped `center.proj(parent.orient)` with deterministic `WindowId` tie-breaker.
        projected.sort_by(|a, b| {
            b.unclamped_proj
                .cmp(&a.unclamped_proj)
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut by_parent: HashMap<ContainerKey, Vec<&ProjectedFloat>> = HashMap::new();
        for entry in &projected {
            by_parent.entry(entry.parent).or_default().push(entry);
        }
        for (parent, mut entries) in by_parent {
            entries.sort_by(|a, b| {
                b.insert_idx
                    .cmp(&a.insert_idx)
                    .then_with(|| b.unclamped_proj.cmp(&a.unclamped_proj))
                    .then_with(|| a.id.cmp(&b.id))
            });
            if let Some(list) = self.children.get_mut(&parent) {
                for entry in entries {
                    let pos = entry.insert_idx.min(list.len());
                    list.insert(pos, TilingChild::Window(entry.window));
                    self.parent_of_window.insert(entry.window, parent);
                }
            }
        }

        // Exact Ephemeral MRU Construction (TDD.md §3.4 #4):
        // 1. For each projected floating window in descending `unclamped_proj` order, push_or_raise up to root.
        for entry in &projected {
            self.raise_window_in_ephemeral_mru(entry.window);
        }
        // 2. Re-raise `workspace.most_recent_focusable_window` along its ancestor chain up to root.
        if let Some(mru_win) = world.most_recent_focusable_window(ws) {
            if self.parent_of_window.contains_key(&mru_win) {
                self.raise_window_in_ephemeral_mru(mru_win);
            }
        }
    }

    fn compute_projected_float(
        &self,
        world: &WorldState,
        fw: WindowKey,
        virtual_root: Rect,
        monitor_work_area: Rect,
    ) -> Option<ProjectedFloat> {
        let win_node = world.windows().get(fw)?;
        if !win_node.is_focusable_inhabited() {
            return None;
        }
        let center = win_node
            .floating_rect
            .map_or_else(|| monitor_work_area.center(), Rect::center);
        let clamped = clamp_point_to_rect(center, virtual_root);

        let (parent, insert_idx) =
            if let Some(hit_win) = world.find_tiling_window_at_point(self.root, clamped, true) {
                let parent = self
                    .parent_of_window
                    .get(&hit_win)
                    .copied()
                    .unwrap_or(self.root);
                let orient = self
                    .orientation_of
                    .get(&parent)
                    .copied()
                    .unwrap_or(Orientation::Horizontal);
                let layout = world
                    .containers()
                    .get(parent)
                    .map_or(LayoutKind::Tiles, |c| c.layout);
                let hit_center = world
                    .windows()
                    .get(hit_win)
                    .and_then(|w| w.last_virtual_rect)
                    .map_or_else(|| virtual_root.center(), Rect::center);
                let children_len = self.children.get(&parent).map_or(0, Vec::len);
                let ancestor_idx = self
                    .children
                    .get(&parent)
                    .and_then(|list| list.iter().position(|&c| c == TilingChild::Window(hit_win)))
                    .unwrap_or(0);

                let ge_hit = project_axis(center, orient) >= project_axis(hit_center, orient);
                let idx = match layout {
                    LayoutKind::Tiles => {
                        if ge_hit {
                            ancestor_idx.saturating_add(1).min(children_len)
                        } else {
                            ancestor_idx
                        }
                    }
                    LayoutKind::Accordion => {
                        if ge_hit {
                            children_len
                        } else {
                            0
                        }
                    }
                };
                (parent, idx)
            } else {
                (self.root, 0)
            };

        let orient = self
            .orientation_of
            .get(&parent)
            .copied()
            .unwrap_or(Orientation::Horizontal);
        Some(ProjectedFloat {
            window: fw,
            id: win_node.id,
            parent,
            insert_idx,
            unclamped_proj: project_axis(center, orient),
        })
    }

    fn raise_window_in_ephemeral_mru(&mut self, win: WindowKey) {
        let Some(mut parent) = self.parent_of_window.get(&win).copied() else {
            return;
        };
        let mut child = TilingChild::Window(win);
        let mut guard = 0usize;
        while guard <= self.children.len() {
            guard += 1;
            if let Some(mru_list) = self.mru.get_mut(&parent) {
                mru_list.retain(|&c| c != child);
                mru_list.insert(0, child);
            }
            if let Some(&gp) = self.parent_of_container.get(&parent) {
                child = TilingChild::Container(parent);
                parent = gp;
            } else {
                break;
            }
        }
    }

    /// Returns exact left-to-right DFS leaf order of the projected workspace.
    pub fn dfs_leaves(&self) -> Vec<WindowKey> {
        let mut out = Vec::new();
        self.collect_dfs(self.root, &mut out);
        out
    }

    fn collect_dfs(&self, container: ContainerKey, out: &mut Vec<WindowKey>) {
        if let Some(list) = self.children.get(&container) {
            for &ch in list {
                match ch {
                    TilingChild::Window(wk) => out.push(wk),
                    TilingChild::Container(sub) => self.collect_dfs(sub, out),
                }
            }
        }
    }

    /// Finds the directional neighbor of `origin` inside this workspace (or `None` at boundary),
    /// descending into nested containers with `snapped_to = dir.opposite()` (`FocusCommand.swift:32-33,205-217`).
    pub fn find_directional_neighbor(
        &self,
        origin: WindowKey,
        dir: CardinalDirection,
        wrap_workspace: bool,
    ) -> Option<WindowKey> {
        let mut current = TilingChild::Window(origin);
        let mut parent = self.parent_of_window.get(&origin).copied()?;
        let snapped_to = dir.opposite();

        let mut guard = 0usize;
        while guard <= self.children.len() {
            guard += 1;
            let orient = self
                .orientation_of
                .get(&parent)
                .copied()
                .unwrap_or(Orientation::Horizontal);
            let list = self.children.get(&parent)?;
            let pos = list.iter().position(|&c| c == current)?;

            if orient == dir.orientation() {
                let next_pos = if dir.is_positive() {
                    pos.checked_add(1).filter(|&i| i < list.len())
                } else {
                    pos.checked_sub(1)
                };
                if let Some(idx) = next_pos {
                    return self.descend_snapped_leaf(list[idx], snapped_to);
                }
            }

            if let Some(&gp) = self.parent_of_container.get(&parent) {
                current = TilingChild::Container(parent);
                parent = gp;
            } else {
                break;
            }
        }

        if wrap_workspace {
            return self.wrap_around_workspace(dir);
        }

        None
    }

    /// Wraps focus around the workspace root snapped to `dir.opposite()` (`FocusCommand.swift:121-126`).
    pub fn wrap_around_workspace(&self, dir: CardinalDirection) -> Option<WindowKey> {
        self.find_snapped_leaf(dir.opposite())
    }

    /// Finds the inhabited leaf window snapped toward `snapped_to` (`FocusCommand.swift:205-217`).
    pub fn find_snapped_leaf(&self, snapped_to: CardinalDirection) -> Option<WindowKey> {
        self.descend_snapped_leaf(TilingChild::Container(self.root), snapped_to)
    }

    fn descend_snapped_leaf(
        &self,
        mut node: TilingChild,
        snapped_to: CardinalDirection,
    ) -> Option<WindowKey> {
        let mut guard = 0usize;
        while guard <= self.children.len() {
            guard += 1;
            match node {
                TilingChild::Window(wk) => return Some(wk),
                TilingChild::Container(ck) => {
                    let orient = self
                        .orientation_of
                        .get(&ck)
                        .copied()
                        .unwrap_or(Orientation::Horizontal);
                    let list = self.children.get(&ck)?;
                    let next = if orient == snapped_to.orientation() {
                        if snapped_to.is_positive() {
                            list.last().copied()?
                        } else {
                            list.first().copied()?
                        }
                    } else {
                        self.mru
                            .get(&ck)
                            .and_then(|m| m.first().copied())
                            .or_else(|| list.first().copied())?
                    };
                    node = next;
                }
            }
        }
        None
    }
}

/// Upstream `MonitorInfo.relation(to:)` (`FocusMonitorCommand.swift:51-55`):
/// overlapping Y-ranges mean monitors are arranged horizontally; disjoint Y-ranges mean vertically.
fn monitor_relation(a: Rect, b: Rect) -> Orientation {
    let a_min = i64::from(a.y);
    let a_max = i64::from(a.y) + i64::from(a.height.max(0));
    let b_min = i64::from(b.y);
    let b_max = i64::from(b.y) + i64::from(b.height.max(0));
    if a_min >= a_max || b_min >= b_max || (a_min < b_max && b_min < a_max) {
        Orientation::Horizontal
    } else {
        Orientation::Vertical
    }
}

/// Finds the next monitor in `dir` along `dir.orientation()` (matching `FocusMonitorCommand.swift:57-65`).
///
/// Only monitors sharing `monitor_relation(m, origin) == dir.orientation()` participate, so
/// horizontal dual-monitor setups never wrap vertically on `Up`/`Down`.
pub fn find_monitor_in_direction(
    world: &WorldState,
    origin_monitor: MonitorKey,
    dir: CardinalDirection,
    wrap: bool,
) -> Option<MonitorKey> {
    let origin_rect = world.monitors().get(origin_monitor)?.info.rect;
    let mut candidates: Vec<(MonitorKey, Rect)> = world
        .monitor_order()
        .iter()
        .copied()
        .filter_map(|mk| {
            let rect = world.monitors().get(mk)?.info.rect;
            if mk == origin_monitor || monitor_relation(rect, origin_rect) == dir.orientation() {
                Some((mk, rect))
            } else {
                None
            }
        })
        .collect();

    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return wrap.then_some(candidates[0].0);
    }

    candidates.sort_by_key(|&(_, r)| match dir.orientation() {
        Orientation::Horizontal => (r.x, r.y),
        Orientation::Vertical => (r.y, r.x),
    });

    let cur_idx = candidates
        .iter()
        .position(|&(mk, _)| mk == origin_monitor)?;
    if dir.is_positive() {
        if cur_idx + 1 < candidates.len() {
            Some(candidates[cur_idx + 1].0)
        } else if wrap {
            Some(candidates[0].0)
        } else {
            None
        }
    } else if cur_idx > 0 {
        Some(candidates[cur_idx - 1].0)
    } else if wrap {
        Some(candidates[candidates.len() - 1].0)
    } else {
        None
    }
}

fn resolve_inhabited_through_must_be_flattened(
    world: &WorldState,
    mut child: TilingChild,
) -> Option<TilingChild> {
    let mut guard = 0usize;
    while guard <= world.containers().len() {
        guard += 1;
        match child {
            TilingChild::Window(wk) => {
                return world
                    .windows()
                    .get(wk)
                    .is_some_and(crate::world::WindowNode::is_focusable_inhabited)
                    .then_some(TilingChild::Window(wk));
            }
            TilingChild::Container(ck) => {
                let c = world.containers().get(ck)?;
                if c.life_status == ContainerLifeStatus::DeadOrInvisible {
                    return None;
                }
                if c.life_status == ContainerLifeStatus::MustBeFlattened {
                    let sole = c
                        .children()
                        .iter()
                        .copied()
                        .find(|&sub| world.is_child_inhabited(sub))?;
                    child = sole;
                    continue;
                }
                return world
                    .is_child_inhabited(TilingChild::Container(ck))
                    .then_some(TilingChild::Container(ck));
            }
        }
    }
    None
}

fn clamp_point_to_rect(pt: Point, rect: Rect) -> Point {
    let max_x = rect.x.saturating_add(rect.width.saturating_sub(1).max(0));
    let max_y = rect.y.saturating_add(rect.height.saturating_sub(1).max(0));
    Point {
        x: pt.x.clamp(rect.x, max_x),
        y: pt.y.clamp(rect.y, max_y),
    }
}

const fn project_axis(pt: Point, orient: Orientation) -> i32 {
    match orient {
        Orientation::Horizontal => pt.x,
        Orientation::Vertical => pt.y,
    }
}
