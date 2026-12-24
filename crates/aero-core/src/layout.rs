//! DPI-aware proportional layout solver (`tiles`, `accordion`, `fullscreen`),
//! symmetric saturation-safe water-filling `resize`, and `balance-sizes` (TDD.md §3.3).

use smallvec::SmallVec;

use crate::world::{
    ContainerKey, ContainerLifeStatus, ContainerParent, DEFAULT_MIN_TILE_LOGICAL_PX, GapConfig,
    LayoutKind, MIN_WEIGHT, Orientation, TilingChild, WindowKey, WindowNode, WindowPlacement,
    WorkspaceKey, WorldState, sanitize_weight, usize_to_f64,
};
use aero_platform::{Point, Rect};

/// Target dimension for `resize` (`TDD.md §3.3 #4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeDimension {
    Width,
    Height,
    Smart,
    SmartOpposite,
}

/// Resize delta/target mode in logical config units (scaled by `MonitorInfo::unit_scale()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeMode {
    Add(i32),
    Sub(i32),
    Set(i32),
}

/// Computed layout output for a workspace (mapping each visible window to its target physical rect).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceLayoutOutput {
    pub window_rects: Vec<(WindowKey, Rect)>,
}

/// Which side of the dragged window is absorbing the drag-resize delta (upstream `resizeWithMouse.swift`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragSide {
    /// Siblings strictly before the dragged tile (`0..dragged_index`, e.g. dragging left/top edge).
    Before,
    /// Siblings strictly after the dragged tile (`dragged_index+1..k`, e.g. dragging right/bottom edge).
    After,
}

/// Pre-drag snapshot enabling smooth single-sided and multi-level mouse drag-resize (TDD.md §3.3 #4).
#[derive(Debug, Clone)]
pub struct DragResizeSnapshot {
    pub container: ContainerKey,
    pub orientation: Orientation,
    pub virtual_span: f64,
    pub dragged_index: usize,
    pub child_weights: Vec<(TilingChild, f64)>,
}

#[derive(Clone, Copy)]
struct LayoutMetrics {
    unit_scale: f64,
    inner_horizontal: i32,
    inner_vertical: i32,
}

impl WorldState {
    /// Scales a logical config length into `monitor`'s native coordinate space (TDD.md §3.3 #1).
    pub fn scale_logical_px(logical: i32, unit_scale: f64) -> i32 {
        let scaled = (f64::from(logical) * unit_scale).round();
        if !scaled.is_finite() || scaled <= 0.0 {
            0
        } else if scaled >= f64::from(i32::MAX) {
            i32::MAX
        } else {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "value is explicitly clamped to [0, i32::MAX]"
            )]
            let px = scaled as i32;
            px
        }
    }

    /// Computes `(virtual_root_rect, physical_root_rect, unit_scale)` for `ws`.
    pub fn workspace_root_rects(&self, ws: WorkspaceKey) -> Option<(Rect, Rect, f64)> {
        let (virtual_root, physical_root, metrics) = self.workspace_layout_inputs(ws)?;
        Some((virtual_root, physical_root, metrics.unit_scale))
    }

    fn workspace_layout_inputs(&self, ws: WorkspaceKey) -> Option<(Rect, Rect, LayoutMetrics)> {
        let ws_node = self.workspaces.get(ws)?;
        let mon = self.monitors.get(ws_node.monitor)?;
        let unit_scale = mon.info.unit_scale();
        let gaps = if self.settings.monitor_gaps.is_empty() {
            self.settings.gaps
        } else {
            let index = self
                .monitor_order
                .iter()
                .position(|&mk| mk == ws_node.monitor)?;
            *self.settings.monitor_gaps.get(index)?
        };
        let virtual_root = inset_outer_gaps(mon.info.work_area, gaps, unit_scale);
        let inset_h = i32::try_from(mon.info.tiling_height_inset).unwrap_or(i32::MAX);
        let physical_root = Rect::new(
            virtual_root.x,
            virtual_root.y,
            virtual_root.width,
            virtual_root.height.saturating_sub(inset_h).max(0),
        );
        let metrics = LayoutMetrics {
            unit_scale,
            inner_horizontal: Self::scale_logical_px(gaps.inner_horizontal, unit_scale),
            inner_vertical: Self::scale_logical_px(gaps.inner_vertical, unit_scale),
        };
        Some((virtual_root, physical_root, metrics))
    }

    /// Pure on-demand virtual layout pass ensuring `last_virtual_rect` is fresh on `ws` even on
    /// background workspaces or mid-command chains (TDD.md §3.3 #4, §3.4).
    pub fn ensure_virtual_rects_fresh(&mut self, ws: WorkspaceKey) {
        let Some((virtual_root, _, metrics)) = self.workspace_layout_inputs(ws) else {
            return;
        };
        let Some(root) = self.workspaces.get(ws).map(|w| w.root_tiling) else {
            return;
        };
        self.layout_container_recursive(root, virtual_root, virtual_root, metrics, true, None);
    }

    /// Runs full DPI-aware layout on `ws`, enforcing `I9` fullscreen rules on visible workspaces,
    /// caching both `last_virtual_rect` and `last_physical_rect`, and returning target physical rects.
    pub fn layout_workspace(&mut self, ws: WorkspaceKey) -> WorkspaceLayoutOutput {
        let Some((virtual_root, physical_root, metrics)) = self.workspace_layout_inputs(ws) else {
            return WorkspaceLayoutOutput::default();
        };
        let Some(ws_node) = self.workspaces.get(ws) else {
            return WorkspaceLayoutOutput::default();
        };
        let root = ws_node.root_tiling;
        let monitor_work_area = self
            .monitors
            .get(ws_node.monitor)
            .map_or(virtual_root, |m| m.info.work_area);
        let is_visible = self.is_workspace_visible(ws);

        let mut output = WorkspaceLayoutOutput::default();

        // Enforce `I9` fullscreen uniqueness & auto-clear on visible workspaces.
        let active_fullscreen_tiling = if is_visible {
            self.enforce_visible_fullscreen_tiling_i9(root)
        } else {
            None
        };

        self.layout_container_recursive(
            root,
            virtual_root,
            physical_root,
            metrics,
            false,
            Some(&mut output),
        );

        // Apply WM fullscreen override for the active fullscreen tiling window (`I9`).
        if let Some(fs_wk) = active_fullscreen_tiling {
            let no_outer = self
                .windows
                .get(fs_wk)
                .is_some_and(|w| w.no_outer_gaps_in_fullscreen);
            let fs_rect = if no_outer {
                monitor_work_area
            } else {
                virtual_root
            };
            if let Some(w) = self.windows.get_mut(fs_wk) {
                w.last_physical_rect = Some(fs_rect);
                if fs_rect.width > 0 && fs_rect.height > 0 {
                    w.last_restore_rect = fs_rect;
                }
            }
            if let Some(entry) = output.window_rects.iter_mut().find(|(k, _)| *k == fs_wk) {
                entry.1 = fs_rect;
            } else {
                output.window_rects.push((fs_wk, fs_rect));
            }
        }

        // Layout floating windows (clearing floating `is_fullscreen` after one-shot resize on visible ws, `I9`).
        let floating: Vec<WindowKey> = self
            .workspaces
            .get(ws)
            .map(|w| w.floating_windows.clone())
            .unwrap_or_default();
        for fw in floating {
            if let Some(w) = self.windows.get_mut(fw) {
                if !w.is_focusable_inhabited() {
                    continue;
                }
                let rect = if is_visible && w.is_fullscreen {
                    let fs_rect = if w.no_outer_gaps_in_fullscreen {
                        monitor_work_area
                    } else {
                        virtual_root
                    };
                    w.is_fullscreen = false;
                    if fs_rect.width > 0 && fs_rect.height > 0 {
                        w.floating_rect = Some(fs_rect);
                        fs_rect
                    } else {
                        w.floating_rect.unwrap_or(w.last_restore_rect)
                    }
                } else {
                    w.floating_rect.unwrap_or(w.last_restore_rect)
                };
                w.last_virtual_rect = Some(rect);
                w.last_physical_rect = Some(rect);
                if rect.width > 0 && rect.height > 0 {
                    w.last_restore_rect = rect;
                }
                output.window_rects.push((fw, rect));
            }
        }

        if let Some(w) = self.workspaces.get_mut(ws) {
            w.layout_dirty = false;
        }

        output
    }

    fn enforce_visible_fullscreen_tiling_i9(&mut self, root: ContainerKey) -> Option<WindowKey> {
        let mru_tiling = self.most_recent_inhabited_tiling_window(root);
        let mut active_fullscreen_tiling: Option<WindowKey> = None;
        let mut stack = vec![root];
        while let Some(ck) = stack.pop() {
            let children: SmallVec<[TilingChild; 8]> = self
                .containers
                .get(ck)
                .map(|c| c.children.clone())
                .unwrap_or_default();
            for ch in children {
                match ch {
                    TilingChild::Window(wk) => {
                        if let Some(w) = self.windows.get_mut(wk) {
                            if w.is_focusable_inhabited()
                                && !w.is_user_manipulating
                                && w.is_fullscreen
                            {
                                if Some(wk) == mru_tiling {
                                    active_fullscreen_tiling = Some(wk);
                                } else {
                                    w.is_fullscreen = false;
                                }
                            }
                        }
                    }
                    TilingChild::Container(sub) => stack.push(sub),
                }
            }
        }
        active_fullscreen_tiling
    }

    /// Runs `layout_workspace` on every workspace in `WorldState`.
    pub fn layout_all_workspaces(&mut self) {
        let ws_keys: Vec<WorkspaceKey> = self.workspaces.keys().collect();
        for ws in ws_keys {
            let _ = self.layout_workspace(ws);
        }
    }

    /// Runs `layout_workspace` on every currently visible workspace across all monitors (`I9`).
    pub fn layout_all_visible_workspaces(&mut self) {
        let visible: SmallVec<[WorkspaceKey; 8]> = self
            .monitor_order
            .iter()
            .filter_map(|&mk| self.monitors.get(mk).map(|m| m.visible_workspace))
            .collect();
        for ws in visible {
            let _ = self.layout_workspace(ws);
        }
    }

    fn layout_container_recursive(
        &mut self,
        container: ContainerKey,
        virtual_rect: Rect,
        physical_rect: Rect,
        metrics: LayoutMetrics,
        virtual_only: bool,
        out: Option<&mut WorkspaceLayoutOutput>,
    ) {
        if let Some(c) = self.containers.get_mut(container) {
            c.last_virtual_rect = Some(virtual_rect);
            if !virtual_only {
                c.last_physical_rect = Some(physical_rect);
            }
        }

        let Some((orientation, layout, status, children, mru_order)) =
            self.containers.get(container).map(|c| {
                (
                    c.orientation,
                    c.layout,
                    c.life_status,
                    c.children.clone(),
                    c.mru_order.clone(),
                )
            })
        else {
            return;
        };

        let inhabited: SmallVec<[TilingChild; 8]> = children
            .into_iter()
            .filter(|&ch| self.is_child_inhabited(ch))
            .collect();
        if inhabited.is_empty() {
            return;
        }

        // `MustBeFlattened` containers act transparently: forward parent rect verbatim with 0 extra padding.
        if status == ContainerLifeStatus::MustBeFlattened && inhabited.len() == 1 {
            self.apply_child_layout(
                inhabited[0],
                virtual_rect,
                physical_rect,
                metrics,
                virtual_only,
                out,
            );
            return;
        }

        match layout {
            LayoutKind::Tiles => {
                self.layout_tiles_children(
                    &inhabited,
                    orientation,
                    virtual_rect,
                    physical_rect,
                    metrics,
                    virtual_only,
                    out,
                );
            }
            LayoutKind::Accordion => {
                self.layout_accordion_children(
                    &inhabited,
                    &mru_order,
                    orientation,
                    virtual_rect,
                    physical_rect,
                    metrics,
                    virtual_only,
                    out,
                );
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "layout pass threads explicit geometry and config parameters cleanly"
    )]
    fn layout_tiles_children(
        &mut self,
        inhabited: &[TilingChild],
        orientation: Orientation,
        virtual_rect: Rect,
        physical_rect: Rect,
        metrics: LayoutMetrics,
        virtual_only: bool,
        mut out: Option<&mut WorkspaceLayoutOutput>,
    ) {
        let weights: SmallVec<[f64; 8]> = inhabited
            .iter()
            .map(|&ch| self.tiling_child_weight(ch))
            .collect();

        let (v_axis_span, p_axis_span) = match orientation {
            Orientation::Horizontal => (virtual_rect.width.max(0), physical_rect.width.max(0)),
            Orientation::Vertical => (virtual_rect.height.max(0), physical_rect.height.max(0)),
        };

        let v_spans = allocate_proportional_spans(v_axis_span, &weights);
        let p_spans = if virtual_only {
            v_spans.clone()
        } else {
            allocate_proportional_spans(p_axis_span, &weights)
        };

        let inner_gap = match orientation {
            Orientation::Horizontal => metrics.inner_horizontal,
            Orientation::Vertical => metrics.inner_vertical,
        };
        let k = inhabited.len();

        let mut v_cursor = match orientation {
            Orientation::Horizontal => virtual_rect.x,
            Orientation::Vertical => virtual_rect.y,
        };
        let mut p_cursor = match orientation {
            Orientation::Horizontal => physical_rect.x,
            Orientation::Vertical => physical_rect.y,
        };

        for (i, &child) in inhabited.iter().enumerate() {
            let v_span = v_spans[i];
            let p_span = p_spans[i];
            let (pad_before, pad_after) = split_inner_gap_for_index(inner_gap, i, k);

            let child_virtual_rect =
                slice_rect_along_axis(virtual_rect, orientation, v_cursor, v_span);
            let child_physical_slot =
                slice_rect_along_axis(physical_rect, orientation, p_cursor, p_span);
            let child_physical_rect =
                shrink_rect_along_axis(child_physical_slot, orientation, pad_before, pad_after);

            v_cursor = v_cursor.saturating_add(v_span);
            p_cursor = p_cursor.saturating_add(p_span);

            self.apply_child_layout(
                child,
                child_virtual_rect,
                child_physical_rect,
                metrics,
                virtual_only,
                out.as_deref_mut(),
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "accordion layout pass threads explicit geometry and MRU parameters cleanly"
    )]
    fn layout_accordion_children(
        &mut self,
        inhabited: &[TilingChild],
        mru_order: &[TilingChild],
        orientation: Orientation,
        virtual_rect: Rect,
        physical_rect: Rect,
        metrics: LayoutMetrics,
        virtual_only: bool,
        mut out: Option<&mut WorkspaceLayoutOutput>,
    ) {
        let k = inhabited.len();
        let mru_index = mru_order
            .iter()
            .find_map(|mru_child| inhabited.iter().position(|ch| ch == mru_child))
            .unwrap_or(0);
        let pad = Self::scale_logical_px(self.settings.accordion_padding, metrics.unit_scale);

        for (i, &child) in inhabited.iter().enumerate() {
            let (pad_before, pad_after) = accordion_padding_for_index(pad, i, k, mru_index);
            // Upstream `layoutRecursive.swift:174,182`: pass `virtual_rect` UNSHRUNK to accordion
            // children so nested `.tiles` resize spans and floating hit-testing stay exact.
            let child_physical_rect =
                shrink_rect_along_axis(physical_rect, orientation, pad_before, pad_after);

            self.apply_child_layout(
                child,
                virtual_rect,
                child_physical_rect,
                metrics,
                virtual_only,
                out.as_deref_mut(),
            );
        }
    }

    fn apply_child_layout(
        &mut self,
        child: TilingChild,
        virtual_rect: Rect,
        physical_rect: Rect,
        metrics: LayoutMetrics,
        virtual_only: bool,
        out: Option<&mut WorkspaceLayoutOutput>,
    ) {
        match child {
            TilingChild::Window(wk) => {
                if let Some(w) = self.windows.get_mut(wk) {
                    w.last_virtual_rect = Some(virtual_rect);
                    if !virtual_only {
                        w.last_physical_rect = Some(physical_rect);
                        if physical_rect.width > 0 && physical_rect.height > 0 {
                            w.last_restore_rect = physical_rect;
                        }
                    }
                }
                if !virtual_only {
                    if let Some(output) = out {
                        output.window_rects.push((wk, physical_rect));
                    }
                }
            }
            TilingChild::Container(sub_ck) => {
                self.layout_container_recursive(
                    sub_ck,
                    virtual_rect,
                    physical_rect,
                    metrics,
                    virtual_only,
                    out,
                );
            }
        }
    }

    /// Recursively equalizes weights of inhabited children in every `.tiles` container on `ws`,
    /// preserving total weight scale relative to `Invisible` tombstones (TDD.md §3.3 #2).
    pub fn balance_sizes(&mut self, ws: WorkspaceKey) {
        let Some(root) = self.workspaces.get(ws).map(|w| w.root_tiling) else {
            return;
        };
        let mut stack = vec![root];
        while let Some(ck) = stack.pop() {
            let Some((layout, children)) = self
                .containers
                .get(ck)
                .map(|c| (c.layout, c.children.clone()))
            else {
                continue;
            };
            if layout == LayoutKind::Tiles {
                let inhabited: SmallVec<[TilingChild; 8]> = children
                    .iter()
                    .copied()
                    .filter(|&ch| self.is_child_inhabited(ch))
                    .collect();
                if !inhabited.is_empty() {
                    let sum: f64 = inhabited
                        .iter()
                        .map(|&ch| self.tiling_child_weight(ch))
                        .sum();
                    let mean = sanitize_weight(sum / usize_to_f64(inhabited.len()));
                    for ch in inhabited {
                        self.set_tiling_child_weight(ch, mean);
                    }
                }
            }
            for ch in children {
                if let TilingChild::Container(sub) = ch {
                    stack.push(sub);
                }
            }
        }
        if let Some(w) = self.workspaces.get_mut(ws) {
            w.layout_dirty = true;
        }
    }

    /// Resizes `win` along `dimension` using symmetric saturation-safe water-filling clamping
    /// (TDD.md §3.3 #4). Returns `true` if a resizeable `.tiles` ancestor was found and updated.
    pub fn resize_window(
        &mut self,
        win: WindowKey,
        dimension: ResizeDimension,
        mode: ResizeMode,
    ) -> bool {
        let Some((target_child, parent_ck, orientation)) = self.find_resize_target(win, dimension)
        else {
            return false;
        };
        let Some(ws) = self.container_workspace(parent_ck) else {
            return false;
        };

        // Ensure virtual rects are fresh (works identically on background workspaces & chained cmds).
        self.ensure_virtual_rects_fresh(ws);
        let unit_scale = self
            .workspaces
            .get(ws)
            .and_then(|w| self.monitors.get(w.monitor))
            .map_or(1.0, |m| m.info.unit_scale());

        let virtual_span = self
            .containers
            .get(parent_ck)
            .and_then(|c| c.last_virtual_rect)
            .map_or(0.0, |r| match orientation {
                Orientation::Horizontal => f64::from(r.width.max(0)),
                Orientation::Vertical => f64::from(r.height.max(0)),
            });
        if virtual_span <= 0.0 {
            return false;
        }

        let inhabited: SmallVec<[TilingChild; 8]> = self
            .containers
            .get(parent_ck)
            .map(|c| {
                c.children
                    .iter()
                    .copied()
                    .filter(|&ch| self.is_child_inhabited(ch))
                    .collect()
            })
            .unwrap_or_default();
        if inhabited.len() <= 1 {
            return false;
        }

        let Some(target_pos) = inhabited.iter().position(|&ch| ch == target_child) else {
            return false;
        };

        let mut weights: SmallVec<[f64; 8]> = inhabited
            .iter()
            .map(|&ch| self.tiling_child_weight(ch))
            .collect();
        let total_w: f64 = weights.iter().sum();
        if total_w <= 0.0 || !total_w.is_finite() {
            return false;
        }

        let px_delta = match mode {
            ResizeMode::Add(px) => f64::from(px) * unit_scale,
            ResizeMode::Sub(px) => -f64::from(px) * unit_scale,
            ResizeMode::Set(target_px) => {
                f64::from(target_px) * unit_scale - virtual_span * (weights[target_pos] / total_w)
            }
        };

        let min_tile_px = (DEFAULT_MIN_TILE_LOGICAL_PX * unit_scale).round().max(1.0);
        apply_water_filling_resize(
            &mut weights,
            target_pos,
            px_delta,
            virtual_span,
            min_tile_px,
        );

        for (ch, new_w) in inhabited.into_iter().zip(weights) {
            self.set_tiling_child_weight(ch, new_w);
        }
        if let Some(w) = self.workspaces.get_mut(ws) {
            w.layout_dirty = true;
        }
        true
    }

    /// Captures a pre-drag snapshot of all same-orientation `.tiles` ancestors of `win` for
    /// single-sided / multi-level mouse drag-resize (TDD.md §3.3 #4).
    pub fn snapshot_drag_resize(
        &mut self,
        win: WindowKey,
        orientation: Orientation,
    ) -> Vec<DragResizeSnapshot> {
        let Some(ws) = self.window_workspace(win) else {
            return Vec::new();
        };
        self.ensure_virtual_rects_fresh(ws);

        let mut snapshots = Vec::new();
        let mut current = TilingChild::Window(win);
        while let Some((parent, _)) = self.nearest_alive_tiling_parent(current) {
            if let Some(p_node) = self.containers.get(parent) {
                if p_node.layout == LayoutKind::Tiles && p_node.orientation == orientation {
                    let virtual_span =
                        p_node.last_virtual_rect.map_or(0.0, |r| match orientation {
                            Orientation::Horizontal => f64::from(r.width.max(0)),
                            Orientation::Vertical => f64::from(r.height.max(0)),
                        });
                    if virtual_span > 0.0 {
                        let direct_branch = self.direct_child_under(parent, current);
                        let child_weights: Vec<(TilingChild, f64)> = p_node
                            .children
                            .iter()
                            .copied()
                            .filter(|&ch| self.is_child_inhabited(ch))
                            .map(|ch| (ch, self.tiling_child_weight(ch)))
                            .collect();
                        if child_weights.len() > 1 {
                            if let Some(dragged_index) = direct_branch
                                .and_then(|b| child_weights.iter().position(|&(ch, _)| ch == b))
                            {
                                snapshots.push(DragResizeSnapshot {
                                    container: parent,
                                    orientation,
                                    virtual_span,
                                    dragged_index,
                                    child_weights,
                                });
                            }
                        }
                    }
                }
            }
            current = TilingChild::Container(parent);
        }
        snapshots
    }

    /// Applies a single-sided mouse drag-resize (`resizeWithMouse.swift:60-84`, TDD.md §3.3 #4):
    /// adjusts ONLY `snapshot.dragged_index` against siblings strictly on `side` (`0..dragged_index`
    /// for `DragSide::Before`, `dragged_index+1..k` for `DragSide::After`) while leaving opposite
    /// siblings untouched. Positive `px_delta` grows the dragged tile; negative shrinks it.
    pub fn apply_drag_resize_snapshot(
        &mut self,
        snapshot: &DragResizeSnapshot,
        side: DragSide,
        px_delta: f64,
    ) -> bool {
        self.apply_drag_resize_snapshot_delta(snapshot, side, px_delta)
            .is_some()
    }

    /// Multi-level one-sided mouse drag-resize (`TDD.md §3.3 #4`, Review #2 `C2`):
    ///
    /// Finds the innermost `.tiles` ancestor in `snapshots` with a non-empty `side` range,
    /// clamps `px_delta` across BOTH that ancestor AND every intermediate container's `eff_min`,
    /// applies the single-sided resize at `snapshots[target_idx]`, and updates each intermediate
    /// container's dragged-branch weight via `w_i' = w_i + (applied_delta / S_c) * W_c` so every
    /// untouched inner sibling retains its exact pre-drag pixel span while satisfying `I6`/`I10`.
    pub fn apply_multi_level_drag_resize(
        &mut self,
        snapshots: &[DragResizeSnapshot],
        side: DragSide,
        px_delta: f64,
    ) -> bool {
        if snapshots.is_empty() || !px_delta.is_finite() {
            return false;
        }
        let target_idx = snapshots.iter().position(|snap| {
            let k = snap.child_weights.len();
            if k <= 1 || snap.dragged_index >= k {
                return false;
            }
            let side_range = match side {
                DragSide::Before => 0..snap.dragged_index,
                DragSide::After => (snap.dragged_index + 1)..k,
            };
            !side_range.is_empty()
        });
        let Some(target_idx) = target_idx else {
            return false;
        };

        // Validate freshness across all containers in `0..=target_idx`.
        for snap in &snapshots[..=target_idx] {
            if !self.is_drag_snapshot_fresh(snap) {
                return false;
            }
        }
        let Some(ws) = self.container_workspace(snapshots[target_idx].container) else {
            return false;
        };
        let unit_scale = self
            .workspaces
            .get(ws)
            .and_then(|w| self.monitors.get(w.monitor))
            .map_or(1.0, |m| m.info.unit_scale());
        let min_tile_px = (DEFAULT_MIN_TILE_LOGICAL_PX * unit_scale).round().max(1.0);

        // Constrain shrink delta against every intermediate container so no intermediate dragged
        // branch can drop below `eff_min` or `<= 0.0` weight (`I6`/`I10`).
        let mut min_allowed_delta = f64::NEG_INFINITY;
        for snap in &snapshots[..target_idx] {
            let k = snap.child_weights.len();
            let total_w: f64 = snap
                .child_weights
                .iter()
                .map(|&(_, w)| sanitize_weight(w))
                .sum();
            if total_w <= 0.0 || !total_w.is_finite() {
                return false;
            }
            let w_i = sanitize_weight(snap.child_weights[snap.dragged_index].1);
            let s_i = snap.virtual_span * (w_i / total_w);
            let eff_min_px = min_tile_px
                .min(snap.virtual_span / usize_to_f64(k))
                .max(1.0);
            let bound = (eff_min_px - s_i).min(0.0);
            if bound > min_allowed_delta {
                min_allowed_delta = bound;
            }
        }
        let constrained_delta = px_delta.max(min_allowed_delta);

        let Some(applied_delta) =
            self.apply_drag_resize_snapshot_delta(&snapshots[target_idx], side, constrained_delta)
        else {
            return false;
        };

        // Update intermediate containers via exact proportional identity `w_i' = w_i + (Δ/S_c) * W_c`.
        for snap in &snapshots[..target_idx] {
            let total_w: f64 = snap
                .child_weights
                .iter()
                .map(|&(_, w)| sanitize_weight(w))
                .sum();
            for (idx, &(child, orig_w)) in snap.child_weights.iter().enumerate() {
                let base_w = sanitize_weight(orig_w);
                let new_w = if idx == snap.dragged_index {
                    sanitize_weight(base_w + (applied_delta / snap.virtual_span) * total_w)
                } else {
                    base_w
                };
                self.set_tiling_child_weight(child, new_w);
            }
        }
        self.reset_closed_windows_cache();
        if let Some(w) = self.workspaces.get_mut(ws) {
            w.layout_dirty = true;
        }
        true
    }

    fn is_drag_snapshot_fresh(&self, snapshot: &DragResizeSnapshot) -> bool {
        let k = snapshot.child_weights.len();
        if k <= 1
            || snapshot.dragged_index >= k
            || !snapshot.virtual_span.is_finite()
            || snapshot.virtual_span <= 0.0
        {
            return false;
        }
        let Some(c_node) = self.containers.get(snapshot.container) else {
            return false;
        };
        if c_node.layout != LayoutKind::Tiles
            || c_node.orientation != snapshot.orientation
            || c_node.life_status != ContainerLifeStatus::Alive
        {
            return false;
        }
        let current_inhabited: SmallVec<[TilingChild; 8]> = c_node
            .children
            .iter()
            .copied()
            .filter(|&ch| self.is_child_inhabited(ch))
            .collect();
        current_inhabited.len() == k
            && current_inhabited
                .iter()
                .zip(snapshot.child_weights.iter())
                .all(|(&cur, &(snap_ch, _))| cur == snap_ch)
    }

    fn apply_drag_resize_snapshot_delta(
        &mut self,
        snapshot: &DragResizeSnapshot,
        side: DragSide,
        px_delta: f64,
    ) -> Option<f64> {
        let k = snapshot.child_weights.len();
        if !px_delta.is_finite() || !self.is_drag_snapshot_fresh(snapshot) {
            return None;
        }
        let ws = self.container_workspace(snapshot.container)?;

        let side_range = match side {
            DragSide::Before => 0..snapshot.dragged_index,
            DragSide::After => (snapshot.dragged_index + 1)..k,
        };
        if side_range.is_empty() {
            return None;
        }

        let unit_scale = self
            .workspaces
            .get(ws)
            .and_then(|w| self.monitors.get(w.monitor))
            .map_or(1.0, |m| m.info.unit_scale());
        let min_tile_px = (DEFAULT_MIN_TILE_LOGICAL_PX * unit_scale).round().max(1.0);

        let mut weights: SmallVec<[f64; 8]> = snapshot
            .child_weights
            .iter()
            .map(|&(_, w)| sanitize_weight(w))
            .collect();
        let total_w: f64 = weights.iter().sum();
        if total_w <= 0.0 || !total_w.is_finite() {
            return None;
        }
        let eff_min = ((min_tile_px / snapshot.virtual_span) * total_w)
            .min(total_w / usize_to_f64(k))
            .max(MIN_WEIGHT);

        let max_grow: f64 = weights[side_range.clone()]
            .iter()
            .map(|&w| (w - eff_min).max(0.0))
            .sum();
        let min_delta = (eff_min - weights[snapshot.dragged_index]).min(0.0);
        let raw_delta_w = (px_delta / snapshot.virtual_span) * total_w;
        let clamped_w = raw_delta_w.clamp(min_delta, max_grow);

        weights[snapshot.dragged_index] =
            sanitize_weight(weights[snapshot.dragged_index] + clamped_w);
        if clamped_w > 0.0 {
            water_fill_shrink(&mut weights[side_range], clamped_w, eff_min);
        } else if clamped_w < 0.0 {
            let gain = -clamped_w;
            let side_count = usize_to_f64(side_range.len());
            let per_sibling = gain / side_count;
            for w in &mut weights[side_range] {
                *w = sanitize_weight(*w + per_sibling);
            }
        }

        for ((child, _), new_w) in snapshot.child_weights.iter().zip(weights) {
            self.set_tiling_child_weight(*child, new_w);
        }
        if let Some(w) = self.workspaces.get_mut(ws) {
            w.layout_dirty = true;
        }
        Some((clamped_w / total_w) * snapshot.virtual_span)
    }

    /// Resolves the `(child, parent_container, orientation)` to resize through `Alive` `.tiles`
    /// ancestors (TDD.md §3.3 #4).
    fn find_resize_target(
        &self,
        win: WindowKey,
        dimension: ResizeDimension,
    ) -> Option<(TilingChild, ContainerKey, Orientation)> {
        let mut current = TilingChild::Window(win);
        let mut first_tiles_orient: Option<Orientation> = None;

        while let Some((parent, _)) = self.nearest_alive_tiling_parent(current) {
            let p_node = self.containers.get(parent)?;
            if p_node.layout == LayoutKind::Tiles {
                let desired_orient = match dimension {
                    ResizeDimension::Width => Orientation::Horizontal,
                    ResizeDimension::Height => Orientation::Vertical,
                    ResizeDimension::Smart => p_node.orientation,
                    ResizeDimension::SmartOpposite => {
                        *first_tiles_orient.get_or_insert(p_node.orientation.opposite())
                    }
                };
                if p_node.orientation == desired_orient {
                    // Find direct child of `parent` along our path from `win` (may be a `MustBeFlattened` wrapper).
                    let direct_child = self.direct_child_under(parent, current)?;
                    return Some((direct_child, parent, p_node.orientation));
                }
            }
            current = TilingChild::Container(parent);
        }
        None
    }

    fn direct_child_under(
        &self,
        ancestor: ContainerKey,
        descendant: TilingChild,
    ) -> Option<TilingChild> {
        let mut cur = descendant;
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let parent = match cur {
                TilingChild::Window(wk) => match self.windows.get(wk)?.placement {
                    WindowPlacement::Tiling { parent } => parent,
                    _ => return None,
                },
                TilingChild::Container(ck) => match self.containers.get(ck)?.parent {
                    ContainerParent::Container(p) => p,
                    ContainerParent::Workspace(_) => return None,
                },
            };
            if parent == ancestor {
                return Some(cur);
            }
            cur = TilingChild::Container(parent);
        }
        None
    }

    /// Finds the topmost visible window containing `point` on `ws` (`TDD.md §6.3`, Review #2 `H3`):
    ///
    /// - Returns `None` when `ws` has an active `NativeFullscreen` window covering the Space;
    /// - Checks floating windows in MRU (front-to-back) order first;
    /// - When `fullscreen_covers_all == true` and the tiling tree's MRU window has `is_fullscreen`,
    ///   returns that fullscreen window without falling through to obscured siblings;
    /// - Recurses tiling containers with explicit `allow_nearest_fallback` (`false` for FFM and
    ///   drag-to-swap so menu bar, Dock, and outer gaps never steal focus!).
    pub fn find_visible_window_at_point(
        &self,
        ws: WorkspaceKey,
        point: Point,
        fullscreen_covers_all: bool,
        allow_nearest_fallback: bool,
    ) -> Option<WindowKey> {
        let ws_node = self.workspaces.get(ws)?;
        // Never focus underlying tiled/floating windows behind a native macOS fullscreen Space.
        if ws_node.native_fullscreen_windows.iter().any(|&wk| {
            self.windows
                .get(wk)
                .is_some_and(WindowNode::is_focusable_inhabited)
        }) {
            return None;
        }

        // Floating windows in MRU (topmost-first) z-order win over tiling windows.
        for &wk in &ws_node.mru_windows {
            let Some(win) = self.windows.get(wk) else {
                continue;
            };
            if matches!(win.placement, WindowPlacement::Floating { .. })
                && win.is_focusable_inhabited()
                && win.floating_rect.is_some_and(|r| r.contains_point(point))
            {
                return Some(wk);
            }
        }

        // Check WM `is_fullscreen` tiling window so moving the cursor never exits fullscreen (`H3`).
        let root = ws_node.root_tiling;
        if fullscreen_covers_all {
            if let Some(fs_wk) = self.most_recent_inhabited_tiling_window(root) {
                if let Some(win) = self.windows.get(fs_wk) {
                    if win.is_fullscreen {
                        let fs_rect = win.last_physical_rect.or_else(|| {
                            self.monitors.get(ws_node.monitor).map(|m| m.info.work_area)
                        });
                        if fs_rect.is_some_and(|r| r.contains_point(point)) {
                            return Some(fs_wk);
                        }
                        return None;
                    }
                }
            }
        }

        self.find_tiling_window_at_point_ex(root, point, false, allow_nearest_fallback)
    }

    /// Finds the tiling leaf window containing `point` using cached virtual or physical rects
    /// (used by `FloatingFocusProjection` with nearest-neighbor clamping, TDD.md §3.4).
    pub fn find_tiling_window_at_point(
        &self,
        container: ContainerKey,
        point: Point,
        use_virtual: bool,
    ) -> Option<WindowKey> {
        self.find_tiling_window_at_point_ex(container, point, use_virtual, true)
    }

    /// Strict or fallback tiling hit-test helper (`allow_nearest_fallback = false` for FFM/drag).
    pub fn find_tiling_window_at_point_ex(
        &self,
        container: ContainerKey,
        point: Point,
        use_virtual: bool,
        allow_nearest_fallback: bool,
    ) -> Option<WindowKey> {
        let c_node = self.containers.get(container)?;
        let inhabited: SmallVec<[TilingChild; 8]> = c_node
            .children
            .iter()
            .copied()
            .filter(|&ch| self.is_child_inhabited(ch))
            .collect();
        if inhabited.is_empty() {
            return None;
        }

        // For accordion containers, upstream `moveWithMouse.swift:120-121` always descends
        // directly into the most recent inhabited child (never falling through to background layers).
        if c_node.layout == LayoutKind::Accordion {
            let mru_child = c_node
                .mru_order
                .iter()
                .copied()
                .find(|ch| inhabited.contains(ch))
                .unwrap_or(inhabited[0]);
            if !allow_nearest_fallback
                && !self
                    .tiling_child_cached_rect(mru_child, use_virtual)
                    .is_some_and(|r| r.contains_point(point))
            {
                return None;
            }
            return match mru_child {
                TilingChild::Window(wk) => Some(wk),
                TilingChild::Container(sub) => self.find_tiling_window_at_point_ex(
                    sub,
                    point,
                    use_virtual,
                    allow_nearest_fallback,
                ),
            };
        }

        let ordered = inhabited;

        for &ch in &ordered {
            let rect = self.tiling_child_cached_rect(ch, use_virtual);
            if rect.is_some_and(|r| r.contains_point(point)) {
                match ch {
                    TilingChild::Window(wk) => return Some(wk),
                    TilingChild::Container(sub) => {
                        if let Some(found) = self.find_tiling_window_at_point_ex(
                            sub,
                            point,
                            use_virtual,
                            allow_nearest_fallback,
                        ) {
                            return Some(found);
                        }
                    }
                }
            }
        }

        if !allow_nearest_fallback {
            return None;
        }

        // Fallback: closest inhabited child by center distance (handles exact bottom/right edge clamping).
        let nearest = ordered.iter().copied().min_by_key(|&ch| {
            let center = self
                .tiling_child_cached_rect(ch, use_virtual)
                .map_or(Point::default(), Rect::center);
            let dx = i64::from(center.x) - i64::from(point.x);
            let dy = i64::from(center.y) - i64::from(point.y);
            dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
        })?;
        match nearest {
            TilingChild::Window(wk) => Some(wk),
            TilingChild::Container(sub) => {
                self.find_tiling_window_at_point_ex(sub, point, use_virtual, allow_nearest_fallback)
            }
        }
    }

    pub(crate) fn tiling_child_cached_rect(
        &self,
        child: TilingChild,
        use_virtual: bool,
    ) -> Option<Rect> {
        match child {
            TilingChild::Window(wk) => self.windows.get(wk).and_then(|w| {
                if use_virtual {
                    w.last_virtual_rect
                } else {
                    w.last_physical_rect
                }
            }),
            TilingChild::Container(ck) => self.containers.get(ck).and_then(|c| {
                if use_virtual {
                    c.last_virtual_rect
                } else {
                    c.last_physical_rect
                }
            }),
        }
    }
}

/// Exact largest-remainder integer pixel allocation (`Σ spans == available_span`, zero overlap,
/// ties broken by ascending child index, TDD.md §3.3 #3).
pub fn allocate_proportional_spans(available_span: i32, weights: &[f64]) -> SmallVec<[i32; 8]> {
    let k = weights.len();
    let mut out = SmallVec::with_capacity(k);
    if k == 0 {
        return out;
    }
    let span = available_span.max(0);
    if span == 0 {
        out.resize(k, 0);
        return out;
    }

    // Normalize by `max_w` so huge finite weights (e.g. `[f64::MAX, f64::MAX]`) never overflow `total_w`.
    let max_w: f64 = weights
        .iter()
        .map(|&w| sanitize_weight(w))
        .fold(0.0_f64, f64::max);
    let scale = if max_w.is_finite() && max_w > 0.0 {
        max_w
    } else {
        1.0
    };
    let normalized: SmallVec<[f64; 8]> = weights
        .iter()
        .map(|&w| sanitize_weight(w) / scale)
        .collect();
    let total_w: f64 = normalized.iter().sum();
    let span_f = f64::from(span);

    let mut floors: SmallVec<[i32; 8]> = SmallVec::with_capacity(k);
    let mut remainders: SmallVec<[(usize, f64); 8]> = SmallVec::with_capacity(k);
    let mut floor_sum: i64 = 0;

    for (i, &nw) in normalized.iter().enumerate() {
        let ideal = if total_w.is_finite() && total_w > 0.0 {
            span_f * (nw / total_w)
        } else {
            span_f / usize_to_f64(k)
        };
        let floored = ideal.floor().clamp(0.0, span_f);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "floored is clamped to [0, available_span <= i32::MAX]"
        )]
        let int_part = floored as i32;
        floors.push(int_part);
        floor_sum += i64::from(int_part);
        remainders.push((i, ideal - floored));
    }

    let target = i64::from(span);
    if floor_sum < target {
        let mut leftover = target - floor_sum;
        remainders.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        while leftover > 0 {
            for &(idx, _) in &remainders {
                if leftover == 0 {
                    break;
                }
                floors[idx] = floors[idx].saturating_add(1);
                leftover -= 1;
            }
        }
    } else if floor_sum > target {
        let mut excess = floor_sum - target;
        remainders.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)));
        while excess > 0 {
            let mut reduced = false;
            for &(idx, _) in &remainders {
                if excess == 0 {
                    break;
                }
                if floors[idx] > 0 {
                    floors[idx] -= 1;
                    excess -= 1;
                    reduced = true;
                }
            }
            if !reduced {
                break;
            }
        }
    }

    floors
}

/// Exact odd-gap splitting: `left = g / 2`, `right = g - left` so `right + left == g` ALWAYS
/// (TDD.md §3.3 #3).
pub const fn split_inner_gap_for_index(gap: i32, index: usize, count: usize) -> (i32, i32) {
    if count <= 1 || gap <= 0 {
        return (0, 0);
    }
    let left = gap / 2;
    let right = gap - left;
    if index == 0 {
        (0, right)
    } else if index + 1 == count {
        (left, 0)
    } else {
        (left, right)
    }
}

/// Exact upstream accordion padding priority order around `mru_index` (TDD.md §3.3 #5).
pub const fn accordion_padding_for_index(
    padding: i32,
    index: usize,
    count: usize,
    mru_index: usize,
) -> (i32, i32) {
    if count <= 1 || padding <= 0 {
        return (0, 0);
    }
    let p = padding;
    let p2 = padding.saturating_mul(2);
    if index == 0 {
        (0, p)
    } else if index + 1 == count {
        (p, 0)
    } else if mru_index > 0 && index == mru_index - 1 {
        (0, p2)
    } else if matches!(mru_index.checked_add(1), Some(next) if index == next) {
        (p2, 0)
    } else {
        (p, p)
    }
}

/// Symmetric saturation-safe water-filling resize preserving `I6` (`>= MIN_WEIGHT`) and exact
/// total weight `Σw` unconditionally (TDD.md §3.3 #4).
pub fn apply_water_filling_resize(
    weights: &mut [f64],
    target_idx: usize,
    px_delta: f64,
    virtual_span: f64,
    min_tile_px: f64,
) {
    let k = weights.len();
    if k <= 1
        || target_idx >= k
        || !virtual_span.is_finite()
        || virtual_span <= 0.0
        || !px_delta.is_finite()
    {
        return;
    }
    for w in weights.iter_mut() {
        *w = sanitize_weight(*w);
    }
    let total_w: f64 = weights.iter().sum();
    if total_w <= 0.0 || !total_w.is_finite() {
        return;
    }

    let safe_min_tile_px = if min_tile_px.is_finite() && min_tile_px > 0.0 {
        min_tile_px
    } else {
        0.0
    };
    let eff_min = ((safe_min_tile_px / virtual_span) * total_w)
        .min(total_w / usize_to_f64(k))
        .max(MIN_WEIGHT);

    let max_grow: f64 = weights
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != target_idx)
        .map(|(_, &w)| (w - eff_min).max(0.0))
        .sum();
    let min_delta = (eff_min - weights[target_idx]).min(0.0);
    let raw_delta = (px_delta / virtual_span) * total_w;
    let w_delta = raw_delta.clamp(min_delta, max_grow);

    if w_delta.abs() <= f64::EPSILON * total_w {
        return;
    }

    weights[target_idx] = sanitize_weight(weights[target_idx] + w_delta);

    if w_delta > 0.0 {
        // Distribute shrink `-w_delta` across unclamped siblings via water-filling.
        let mut sibling_weights: SmallVec<[f64; 8]> = weights
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != target_idx)
            .map(|(_, &w)| w)
            .collect();
        water_fill_shrink(&mut sibling_weights, w_delta, eff_min);
        let mut sib_iter = sibling_weights.into_iter();
        for (i, w) in weights.iter_mut().enumerate() {
            if i != target_idx {
                if let Some(new_w) = sib_iter.next() {
                    *w = sanitize_weight(new_w);
                }
            }
        }
    } else {
        // Target shrunk by `-w_delta`: distribute gain evenly across all siblings.
        let sibling_count = usize_to_f64(k - 1);
        let per_sibling = (-w_delta) / sibling_count;
        for (i, w) in weights.iter_mut().enumerate() {
            if i != target_idx {
                *w = sanitize_weight(*w + per_sibling);
            }
        }
    }
}

fn water_fill_shrink(slice: &mut [f64], mut amount: f64, floor: f64) {
    let n = slice.len();
    if n == 0 || amount <= 0.0 {
        return;
    }
    let mut active: SmallVec<[bool; 8]> = SmallVec::with_capacity(n);
    for &w in slice.iter() {
        active.push(w > floor + f64::EPSILON);
    }

    for _ in 0..=n {
        if amount <= 1e-12 {
            break;
        }
        let active_count = active.iter().filter(|&&a| a).count();
        if active_count == 0 {
            break;
        }
        let share = amount / usize_to_f64(active_count);
        let mut taken = 0.0;
        let mut any_capped = false;

        for (i, w) in slice.iter_mut().enumerate() {
            if !active[i] {
                continue;
            }
            let slack = (*w - floor).max(0.0);
            if slack <= share {
                *w = floor;
                taken += slack;
                active[i] = false;
                any_capped = true;
            } else {
                *w -= share;
                taken += share;
            }
        }
        amount = (amount - taken).max(0.0);
        if !any_capped {
            break;
        }
    }
}

fn inset_outer_gaps(work_area: Rect, gaps: GapConfig, unit_scale: f64) -> Rect {
    let left = WorldState::scale_logical_px(gaps.outer_left, unit_scale);
    let right = WorldState::scale_logical_px(gaps.outer_right, unit_scale);
    let top = WorldState::scale_logical_px(gaps.outer_top, unit_scale);
    let bottom = WorldState::scale_logical_px(gaps.outer_bottom, unit_scale);

    let clamped_w = work_area.width.max(0);
    let clamped_h = work_area.height.max(0);
    let eff_left = left.min(clamped_w);
    let eff_top = top.min(clamped_h);
    let width = clamped_w
        .saturating_sub(eff_left)
        .saturating_sub(right)
        .max(0);
    let height = clamped_h
        .saturating_sub(eff_top)
        .saturating_sub(bottom)
        .max(0);
    Rect::new(
        work_area.x.saturating_add(eff_left),
        work_area.y.saturating_add(eff_top),
        width,
        height,
    )
}

fn slice_rect_along_axis(base: Rect, orientation: Orientation, cursor: i32, span: i32) -> Rect {
    match orientation {
        Orientation::Horizontal => Rect::new(cursor, base.y, span.max(0), base.height.max(0)),
        Orientation::Vertical => Rect::new(base.x, cursor, base.width.max(0), span.max(0)),
    }
}

fn shrink_rect_along_axis(
    rect: Rect,
    orientation: Orientation,
    pad_before: i32,
    pad_after: i32,
) -> Rect {
    let before = pad_before.max(0);
    let after = pad_after.max(0);
    match orientation {
        Orientation::Horizontal => {
            let span = rect.width.max(0);
            let eff_before = before.min(span);
            let new_w = span.saturating_sub(eff_before).saturating_sub(after).max(0);
            Rect::new(
                rect.x.saturating_add(eff_before),
                rect.y,
                new_w,
                rect.height.max(0),
            )
        }
        Orientation::Vertical => {
            let span = rect.height.max(0);
            let eff_before = before.min(span);
            let new_h = span.saturating_sub(eff_before).saturating_sub(after).max(0);
            Rect::new(
                rect.x,
                rect.y.saturating_add(eff_before),
                rect.width.max(0),
                new_h,
            )
        }
    }
}
