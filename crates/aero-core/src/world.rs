//! Typed generational-arena `WorldState` and executable invariants `I1`–`I10` (TDD.md §3.1).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use aero_cli_args::LogicalWorkspaceName;
use aero_platform::{CoordSpace, MonitorInfo, PlatformWindowHandle, Point, Rect, SimInstant, Size};
use slotmap::{SlotMap, new_key_type};
use smallvec::SmallVec;

use crate::focus::CardinalDirection;

/// Lower bound on every tiling weight (`I6`, TDD.md §3.1).
pub const MIN_WEIGHT: f64 = 1e-4;
/// Default logical minimum tile dimension before scaling by `MonitorInfo::unit_scale()`.
pub const DEFAULT_MIN_TILE_LOGICAL_PX: f64 = 32.0;

new_key_type! {
    pub struct MonitorKey;
    pub struct WorkspaceKey;
    pub struct ContainerKey;
    pub struct WindowKey;
}

/// Stable external window ID (`--window-id`, `AEROGRID_WINDOW_ID`, `subscribe`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TilingChild {
    Window(WindowKey),
    Container(ContainerKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContainerParent {
    Workspace(WorkspaceKey),
    Container(ContainerKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePlacement {
    Tiling,
    Floating,
    Reclassify,
}

/// Closed placement enum replacing upstream's 6 shim containers + `NilTreeNode` (TDD.md §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowPlacement {
    Tiling {
        parent: ContainerKey,
    },
    Floating {
        workspace: WorkspaceKey,
    },
    NativeFullscreen {
        workspace: WorkspaceKey,
        restore_to: RestorePlacement,
    },
    NativeHiddenApp {
        workspace: WorkspaceKey,
        restore_to: RestorePlacement,
    },
    /// Global (workspace-less, matching upstream `macosMinimizedWindowsContainer`).
    NativeMinimized {
        restore_to: RestorePlacement,
    },
    Popup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowLifeStatus {
    Alive,
    Invisible,
    Dead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerLifeStatus {
    Alive,
    MustBeFlattened,
    DeadOrInvisible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    Horizontal,
    Vertical,
}

impl Orientation {
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutKind {
    Tiles,
    Accordion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DefaultRootOrientation {
    Horizontal,
    Vertical,
    #[default]
    Auto,
}

impl DefaultRootOrientation {
    pub const fn resolve_for_rect(self, rect: Rect) -> Orientation {
        match self {
            Self::Horizontal => Orientation::Horizontal,
            Self::Vertical => Orientation::Vertical,
            Self::Auto => {
                if rect.width >= rect.height {
                    Orientation::Horizontal
                } else {
                    Orientation::Vertical
                }
            }
        }
    }

    const fn auto_axis_changed(old_wa: Rect, new_wa: Rect) -> bool {
        old_wa.width <= 0
            || old_wa.height <= 0
            || !matches!(
                (
                    Self::Auto.resolve_for_rect(old_wa),
                    Self::Auto.resolve_for_rect(new_wa)
                ),
                (Orientation::Horizontal, Orientation::Horizontal)
                    | (Orientation::Vertical, Orientation::Vertical)
            )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DefaultAccordionOrientation {
    #[default]
    Auto,
    Horizontal,
    Vertical,
    Inherit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MruPolicy {
    PromoteToFront,
    PreservePosition,
    InsertAtBack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmanageableReason {
    AccessDenied,
    NativeExclusiveFullscreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manageability {
    Managed,
    Clamped { min_size: Size },
    Unmanageable(UnmanageableReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleHydrationState {
    Unhydrated { detected_at: SimInstant },
    Hydrated,
}

/// Transitional async window states stored without mutating `WindowLifeStatus` or `I7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingTransition {
    PendingClose { deadline: SimInstant },
    PendingNativeFullscreen { deadline: SimInstant },
    PendingNativeMinimize { deadline: SimInstant },
}

/// Per-monitor gap settings in logical units (scaled uniformly by `MonitorInfo::unit_scale()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GapConfig {
    pub inner_horizontal: i32,
    pub inner_vertical: i32,
    pub outer_left: i32,
    pub outer_right: i32,
    pub outer_top: i32,
    pub outer_bottom: i32,
}

/// Pure core layout & normalization configuration (TDD.md §3.2–§3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreSettings {
    pub flatten_containers: bool,
    pub opposite_orientation: bool,
    pub default_root_layout: LayoutKind,
    pub default_root_orientation: DefaultRootOrientation,
    pub default_accordion_orientation: DefaultAccordionOrientation,
    pub accordion_padding: i32,
    pub gaps: GapConfig,
    /// Resolved logical gaps in `monitor_order` for this topology; empty for uniform gaps.
    pub monitor_gaps: Vec<GapConfig>,
    pub persistent_workspaces: Vec<LogicalWorkspaceName>,
    pub force_assigned_workspaces: BTreeMap<LogicalWorkspaceName, usize>,
    /// Exact output IDs, excluding workspaces with explicit pins.
    pub preferred_outputs: BTreeMap<LogicalWorkspaceName, String>,
}

impl Default for CoreSettings {
    fn default() -> Self {
        Self {
            flatten_containers: true,
            opposite_orientation: true,
            default_root_layout: LayoutKind::Tiles,
            default_root_orientation: DefaultRootOrientation::Auto,
            default_accordion_orientation: DefaultAccordionOrientation::Auto,
            accordion_padding: 30,
            gaps: GapConfig::default(),
            monitor_gaps: Vec::new(),
            persistent_workspaces: Vec::new(),
            force_assigned_workspaces: BTreeMap::new(),
            preferred_outputs: BTreeMap::new(),
        }
    }
}

/// Monitor node owning a non-empty partition of workspaces (`I5`, `I10`).
#[derive(Debug, Clone)]
pub struct MonitorNode {
    pub info: MonitorInfo,
    pub is_virtual_fallback: bool,
    pub(crate) workspaces: Vec<WorkspaceKey>,
    pub(crate) workspace_mru: Vec<WorkspaceKey>,
    pub(crate) visible_workspace: WorkspaceKey,
    pub(crate) prev_visible_workspace: Option<WorkspaceKey>,
}

impl MonitorNode {
    pub fn workspaces(&self) -> &[WorkspaceKey] {
        &self.workspaces
    }

    pub fn workspace_mru(&self) -> &[WorkspaceKey] {
        &self.workspace_mru
    }

    pub const fn visible_workspace(&self) -> WorkspaceKey {
        self.visible_workspace
    }

    pub const fn prev_visible_workspace(&self) -> Option<WorkspaceKey> {
        self.prev_visible_workspace
    }
}

/// Workspace node owning a root tiling container, floating/native lists, and `mru_windows` (`I4`).
#[derive(Debug, Clone)]
pub struct WorkspaceNode {
    pub name: LogicalWorkspaceName,
    pub(crate) monitor: MonitorKey,
    pub(crate) root_tiling: ContainerKey,
    pub(crate) floating_windows: Vec<WindowKey>,
    pub(crate) native_fullscreen_windows: Vec<WindowKey>,
    pub(crate) native_hidden_app_windows: Vec<WindowKey>,
    pub(crate) mru_windows: Vec<WindowKey>,
    pub(crate) layout_dirty: bool,
}

impl WorkspaceNode {
    pub const fn monitor(&self) -> MonitorKey {
        self.monitor
    }

    pub const fn root_tiling(&self) -> ContainerKey {
        self.root_tiling
    }

    pub fn floating_windows(&self) -> &[WindowKey] {
        &self.floating_windows
    }

    pub fn native_fullscreen_windows(&self) -> &[WindowKey] {
        &self.native_fullscreen_windows
    }

    pub fn native_hidden_app_windows(&self) -> &[WindowKey] {
        &self.native_hidden_app_windows
    }

    pub fn mru_windows(&self) -> &[WindowKey] {
        &self.mru_windows
    }
}

/// Tiling container node inside a workspace tree.
#[derive(Debug, Clone)]
pub struct ContainerNode {
    pub(crate) parent: ContainerParent,
    pub orientation: Orientation,
    pub layout: LayoutKind,
    pub weight: f64,
    pub(crate) children: SmallVec<[TilingChild; 8]>,
    pub(crate) mru_order: SmallVec<[TilingChild; 8]>,
    pub life_status: ContainerLifeStatus,
    pub last_virtual_rect: Option<Rect>,
    pub last_physical_rect: Option<Rect>,
}

impl ContainerNode {
    pub const fn parent(&self) -> ContainerParent {
        self.parent
    }

    pub fn children(&self) -> &[TilingChild] {
        &self.children
    }

    pub fn mru_order(&self) -> &[TilingChild] {
        &self.mru_order
    }
}

/// Managed window node tracked by `WorldState`.
#[derive(Debug, Clone)]
pub struct WindowNode {
    pub id: WindowId,
    pub(crate) platform_handle: Option<PlatformWindowHandle>,
    pub pid: u32,
    pub process_start_time: u64,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub(crate) placement: WindowPlacement,
    pub life_status: WindowLifeStatus,
    pub weight: f64,
    pub is_fullscreen: bool,
    pub no_outer_gaps_in_fullscreen: bool,
    pub is_user_manipulating: bool,
    pub manageability: Manageability,
    pub title_hydration: TitleHydrationState,
    pub pending_transition: Option<PendingTransition>,
    pub floating_rect: Option<Rect>,
    pub last_virtual_rect: Option<Rect>,
    pub last_physical_rect: Option<Rect>,
    pub last_restore_rect: Rect,
}

impl WindowNode {
    pub const fn platform_handle(&self) -> Option<PlatformWindowHandle> {
        self.platform_handle
    }

    /// Returns the most recent non-empty frame suitable for WAL hide recovery,
    /// skipping zero-dimension transient rects produced when extreme gaps collapse a container.
    pub fn safe_restore_rect(&self) -> Rect {
        self.last_physical_rect
            .filter(|r| r.width > 0 && r.height > 0)
            .or_else(|| self.floating_rect.filter(|r| r.width > 0 && r.height > 0))
            .unwrap_or(self.last_restore_rect)
    }

    pub const fn placement(&self) -> WindowPlacement {
        self.placement
    }

    pub const fn is_alive(&self) -> bool {
        matches!(self.life_status, WindowLifeStatus::Alive)
    }

    pub const fn is_pending_close(&self) -> bool {
        matches!(
            self.pending_transition,
            Some(PendingTransition::PendingClose { .. })
        )
    }

    pub const fn is_pending_native_fullscreen(&self) -> bool {
        matches!(
            self.pending_transition,
            Some(PendingTransition::PendingNativeFullscreen { .. })
        )
    }

    pub const fn is_pending_native_minimize(&self) -> bool {
        matches!(
            self.pending_transition,
            Some(PendingTransition::PendingNativeMinimize { .. })
        )
    }

    pub const fn is_pending_native_transition(&self) -> bool {
        self.is_pending_native_fullscreen() || self.is_pending_native_minimize()
    }

    /// True iff this window is alive and not currently pending close (eligible for focus/tiling).
    pub const fn is_focusable_inhabited(&self) -> bool {
        self.is_alive() && !self.is_pending_close()
    }
}

/// Canonical focus cursor (`I8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalFocus {
    pub workspace: WorkspaceKey,
    pub window: Option<WindowKey>,
}

/// Transient origin remembered after `PendingClose` for an immediately chained directional `focus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastClosedOrigin {
    pub workspace: WorkspaceKey,
    pub rect: Rect,
    pub parent_container: Option<ContainerKey>,
    pub child_index: usize,
}

/// Input parameters for registering a newly discovered window into `WorldState`.
#[derive(Debug, Clone)]
pub struct NewWindowSpec {
    pub handle: PlatformWindowHandle,
    pub pid: u32,
    pub process_start_time: u64,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub initial_rect: Rect,
    pub detected_at: SimInstant,
}

/// Single owned value-type window-manager state backed by generational `SlotMap` arenas.
///
/// All structural mutations execute through sealed atomic mutators preserving `I1`–`I10`.
#[derive(Debug, Clone)]
pub struct WorldState {
    pub settings: CoreSettings,
    preferred_monitors: BTreeMap<LogicalWorkspaceName, (MonitorKey, String)>,
    pub(crate) monitors: SlotMap<MonitorKey, MonitorNode>,
    pub(crate) monitor_order: Vec<MonitorKey>,
    pub(crate) workspaces: SlotMap<WorkspaceKey, WorkspaceNode>,
    pub(crate) workspace_by_name: BTreeMap<LogicalWorkspaceName, WorkspaceKey>,
    pub(crate) containers: SlotMap<ContainerKey, ContainerNode>,
    pub(crate) windows: SlotMap<WindowKey, WindowNode>,
    pub(crate) window_by_id: HashMap<WindowId, WindowKey>,
    pub(crate) window_by_handle: HashMap<PlatformWindowHandle, WindowKey>,
    pub(crate) minimized_windows: Vec<WindowKey>,
    pub(crate) popup_windows: Vec<WindowKey>,
    pub(crate) global_focus: GlobalFocus,
    pub(crate) prev_focused_workspace: Option<WorkspaceKey>,
    pub(crate) last_closed_origin: Option<LastClosedOrigin>,
    pub(crate) closed_windows_cache: Option<Box<Self>>,
    pub(crate) lock_frozen: bool,
    pub(crate) next_window_id: u64,
}

impl WorldState {
    /// Creates a valid `WorldState` satisfying `I1`–`I10` (synthesizing a virtual fallback
    /// monitor if `monitors` is empty so `I5`/`I10` always hold).
    pub fn new(monitors: Vec<MonitorInfo>, settings: CoreSettings) -> Self {
        let mut world = Self::new_empty(settings);

        let initial_monitors: Vec<(MonitorInfo, bool)> = if monitors.is_empty() {
            vec![(synthetic_fallback_monitor_info(), true)]
        } else {
            monitors.into_iter().map(|m| (m, false)).collect()
        };

        let mon_count = initial_monitors.len();
        let primary_idx = initial_monitors
            .iter()
            .position(|(m, _)| m.is_primary)
            .unwrap_or(0);
        let forced_map = world.settings.force_assigned_workspaces.clone();
        let forced_target_idx = |name: &LogicalWorkspaceName| -> Option<usize> {
            forced_map
                .get(name)
                .map(|&raw| if raw < mon_count { raw } else { primary_idx })
        };
        let mut next_default_num = 2usize;
        let mut primary_ws: Option<WorkspaceKey> = None;
        let mut reserved_default_names: BTreeSet<LogicalWorkspaceName> = BTreeSet::new();
        for (idx, (info, is_virtual)) in initial_monitors.into_iter().enumerate() {
            let first = default_workspace_name(1);
            let forced_for_this_mon = forced_map
                .keys()
                .find(|name| {
                    forced_target_idx(name) == Some(idx) && !reserved_default_names.contains(*name)
                })
                .cloned();
            let ws_name = if idx == primary_idx
                && forced_target_idx(&first).is_none_or(|t| t == idx)
                && !reserved_default_names.contains(&first)
            {
                first
            } else if let Some(forced_name) = forced_for_this_mon {
                forced_name
            } else {
                loop {
                    let candidate = default_workspace_name(next_default_num);
                    next_default_num += 1;
                    let pinned_elsewhere = forced_target_idx(&candidate).is_some_and(|t| t != idx);
                    if !pinned_elsewhere && !reserved_default_names.contains(&candidate) {
                        break candidate;
                    }
                }
            };
            reserved_default_names.insert(ws_name.clone());
            let mon_key = world.insert_monitor_with_initial_workspace(info, is_virtual, ws_name);
            if idx == primary_idx {
                primary_ws = world.monitors.get(mon_key).map(|m| m.visible_workspace);
            }
        }

        if let Some(ws_key) = primary_ws {
            world.global_focus = GlobalFocus {
                workspace: ws_key,
                window: None,
            };
        }

        world.sync_preferred_monitors();
        world.instantiate_configured_workspaces();
        world.focus_startup_minimum_workspaces();
        #[cfg(debug_assertions)]
        world.assert_invariants(true, false);
        world
    }

    fn new_empty(settings: CoreSettings) -> Self {
        Self {
            settings,
            preferred_monitors: BTreeMap::new(),
            monitors: SlotMap::with_key(),
            monitor_order: Vec::new(),
            workspaces: SlotMap::with_key(),
            workspace_by_name: BTreeMap::new(),
            containers: SlotMap::with_key(),
            windows: SlotMap::with_key(),
            window_by_id: HashMap::new(),
            window_by_handle: HashMap::new(),
            minimized_windows: Vec::new(),
            popup_windows: Vec::new(),
            global_focus: GlobalFocus {
                workspace: WorkspaceKey::default(),
                window: None,
            },
            prev_focused_workspace: None,
            last_closed_origin: None,
            closed_windows_cache: None,
            lock_frozen: false,
            next_window_id: 1,
        }
    }

    fn insert_monitor_with_initial_workspace(
        &mut self,
        info: MonitorInfo,
        is_virtual_fallback: bool,
        mut initial_ws_name: LogicalWorkspaceName,
    ) -> MonitorKey {
        // Ensure unique workspace name if a caller already reserved it.
        if self.workspace_by_name.contains_key(&initial_ws_name) {
            initial_ws_name = self.next_unused_numeric_workspace_name();
        }
        let orientation = self
            .settings
            .default_root_orientation
            .resolve_for_rect(info.work_area);
        let layout = self.settings.default_root_layout;

        let mon_key = self.monitors.insert(MonitorNode {
            info,
            is_virtual_fallback,
            workspaces: Vec::new(),
            workspace_mru: Vec::new(),
            visible_workspace: WorkspaceKey::default(),
            prev_visible_workspace: None,
        });
        self.monitor_order.push(mon_key);

        let ws_key =
            self.create_workspace_on_monitor(initial_ws_name, mon_key, orientation, layout);
        if let Some(mon) = self.monitors.get_mut(mon_key) {
            mon.visible_workspace = ws_key;
            apply_mru_insert_vec(&mut mon.workspace_mru, ws_key, MruPolicy::PromoteToFront);
        }
        ws_key_mark_dirty(self, ws_key);
        mon_key
    }

    fn create_workspace_on_monitor(
        &mut self,
        name: LogicalWorkspaceName,
        monitor: MonitorKey,
        orientation: Orientation,
        layout: LayoutKind,
    ) -> WorkspaceKey {
        let ws_key = self.workspaces.insert(WorkspaceNode {
            name: name.clone(),
            monitor,
            root_tiling: ContainerKey::default(),
            floating_windows: Vec::new(),
            native_fullscreen_windows: Vec::new(),
            native_hidden_app_windows: Vec::new(),
            mru_windows: Vec::new(),
            layout_dirty: true,
        });
        let root_key = self.containers.insert(ContainerNode {
            parent: ContainerParent::Workspace(ws_key),
            orientation,
            layout,
            weight: 1.0,
            children: SmallVec::new(),
            mru_order: SmallVec::new(),
            life_status: ContainerLifeStatus::Alive,
            last_virtual_rect: None,
            last_physical_rect: None,
        });
        if let Some(ws) = self.workspaces.get_mut(ws_key) {
            ws.root_tiling = root_key;
        }
        self.workspace_by_name.insert(name, ws_key);
        if let Some(mon) = self.monitors.get_mut(monitor) {
            mon.workspaces.push(ws_key);
            apply_mru_insert_vec(&mut mon.workspace_mru, ws_key, MruPolicy::InsertAtBack);
        }
        ws_key
    }

    /// Called only after startup, a configuration reload, or a topology change.
    /// A generational key survives reordering but not removal and replacement.
    pub fn sync_preferred_monitors(&mut self) {
        let mut resolved = BTreeMap::new();
        for (name, id) in &self.settings.preferred_outputs {
            if self.settings.force_assigned_workspaces.contains_key(name) {
                continue;
            }
            let mut matches = self.monitor_order.iter().copied().filter(|&mk| {
                let mon = &self.monitors[mk];
                !mon.is_virtual_fallback && mon.info.preference_id() == Some(id.as_str())
            });
            if let Some(mk) = matches.next()
                && matches.next().is_none()
            {
                resolved.insert(name.clone(), (mk, id.clone()));
            }
        }
        let moves: Vec<_> = resolved
            .iter()
            .filter_map(|(name, target)| {
                let ws = *self.workspace_by_name.get(name)?;
                (self.preferred_monitors.get(name) != Some(target)).then_some((ws, target.0))
            })
            .collect();
        self.preferred_monitors = resolved;
        for (ws, target) in moves {
            self.reparent_workspace(ws, target);
        }
    }

    pub(crate) fn instantiate_configured_workspaces(&mut self) {
        // Create/reparent force-assigned workspaces first so persistent workspaces that are
        // also force-assigned inherit the target monitor's Auto orientation directly.
        let forced: Vec<(LogicalWorkspaceName, usize)> = self
            .settings
            .force_assigned_workspaces
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        for (name, mon_idx) in forced {
            let target_mon = self.monitor_key_at_index_or_primary(mon_idx);
            let ws_key = self.ensure_workspace_on_monitor(&name, target_mon);
            if self.workspaces.get(ws_key).map(|w| w.monitor) != Some(target_mon) {
                self.reparent_workspace(ws_key, target_mon);
            }
        }
        if let Some(target_mon) = self.primary_monitor_key() {
            let persistent = self.settings.persistent_workspaces.clone();
            for name in persistent {
                let target = self
                    .preferred_monitors
                    .get(&name)
                    .map_or(target_mon, |&(key, _)| key);
                let _ = self.ensure_workspace_on_monitor(&name, target);
            }
        }
    }

    fn focus_startup_minimum_workspaces(&mut self) {
        let monitor_keys = self.monitor_order.clone();
        for mon_key in monitor_keys {
            let min_ws = self.monitors.get(mon_key).and_then(|mon| {
                mon.workspaces.iter().copied().min_by(|a, b| {
                    let na = self.workspaces.get(*a).map(|w| &w.name);
                    let nb = self.workspaces.get(*b).map(|w| &w.name);
                    na.cmp(&nb)
                })
            });
            if let Some(ws_key) = min_ws
                && let Some(mon) = self.monitors.get_mut(mon_key)
            {
                mon.visible_workspace = ws_key;
                apply_mru_insert_vec(&mut mon.workspace_mru, ws_key, MruPolicy::PromoteToFront);
            }
        }
        if let Some(primary) = self.primary_monitor_key()
            && let Some(vis) = self.monitors.get(primary).map(|m| m.visible_workspace)
        {
            self.global_focus = GlobalFocus {
                workspace: vis,
                window: self.most_recent_focusable_window(vis),
            };
        }
    }

    // --- Read-only Accessors ---

    pub fn monitors(&self) -> &SlotMap<MonitorKey, MonitorNode> {
        &self.monitors
    }

    pub fn monitor_order(&self) -> &[MonitorKey] {
        &self.monitor_order
    }

    /// Returns the first monitor in `monitor_order` whose `rect` contains `pt`.
    #[must_use]
    pub fn monitor_at_point(&self, pt: Point) -> Option<MonitorKey> {
        self.monitor_order
            .iter()
            .copied()
            .find(|&mk| self.monitors[mk].info.rect.contains_point(pt))
    }

    /// Resolves the target visible workspace for a newly created window from `initial_frame`.
    ///
    /// Uses `initial_frame.center()` when `initial_frame` has positive dimensions, preferring the
    /// currently focused monitor when monitors overlap or are mirrored, and falling back to
    /// `global_focus.workspace` for degenerate or off-screen frames.
    #[must_use]
    pub fn workspace_for_new_window(&self, initial_frame: Rect) -> WorkspaceKey {
        if initial_frame.width > 0 && initial_frame.height > 0 {
            let center = initial_frame.center();
            let focused_ws = self.global_focus.workspace;
            if let Some(focused_mon) = self.workspaces.get(focused_ws).map(|w| w.monitor)
                && self
                    .monitors
                    .get(focused_mon)
                    .is_some_and(|m| m.info.rect.contains_point(center))
            {
                return focused_ws;
            }
            if let Some(mk) = self.monitor_at_point(center) {
                return self.monitors[mk].visible_workspace;
            }
        }
        self.global_focus.workspace
    }

    /// Updates `ws`'s root container orientation to match its monitor's aspect ratio when
    /// `default_root_orientation == Auto` and `ws` is effectively empty.
    pub(crate) fn sync_auto_root_orientation(&mut self, ws: WorkspaceKey) {
        if self.settings.default_root_orientation != DefaultRootOrientation::Auto
            || !self.is_workspace_effectively_empty(ws)
        {
            return;
        }
        let Some((mon, root)) = self.workspaces.get(ws).map(|w| (w.monitor, w.root_tiling)) else {
            return;
        };
        let Some(work_area) = self.monitors.get(mon).map(|m| m.info.work_area) else {
            return;
        };
        if work_area.width <= 0 || work_area.height <= 0 {
            return;
        }
        let desired = DefaultRootOrientation::Auto.resolve_for_rect(work_area);
        let changed = self.containers.get_mut(root).is_some_and(|r| {
            if r.orientation == desired {
                false
            } else {
                r.orientation = desired;
                true
            }
        });
        if changed {
            ws_key_mark_dirty(self, ws);
        }
    }

    /// Re-resolves `Auto` root orientation across all currently empty workspaces.
    pub fn sync_empty_workspaces_auto_orientation(&mut self) {
        if self.settings.default_root_orientation != DefaultRootOrientation::Auto {
            return;
        }
        let ws_keys: Vec<WorkspaceKey> = self.workspaces.keys().collect();
        for ws in ws_keys {
            self.sync_auto_root_orientation(ws);
        }
    }

    pub fn workspaces(&self) -> &SlotMap<WorkspaceKey, WorkspaceNode> {
        &self.workspaces
    }

    pub fn workspace_by_name(&self) -> &BTreeMap<LogicalWorkspaceName, WorkspaceKey> {
        &self.workspace_by_name
    }

    pub fn containers(&self) -> &SlotMap<ContainerKey, ContainerNode> {
        &self.containers
    }

    pub fn windows(&self) -> &SlotMap<WindowKey, WindowNode> {
        &self.windows
    }

    pub fn window_by_id(&self, id: WindowId) -> Option<WindowKey> {
        self.window_by_id.get(&id).copied()
    }

    pub fn window_by_handle(&self, handle: PlatformWindowHandle) -> Option<WindowKey> {
        self.window_by_handle.get(&handle).copied()
    }

    pub const fn global_focus(&self) -> GlobalFocus {
        self.global_focus
    }

    pub const fn prev_focused_workspace(&self) -> Option<WorkspaceKey> {
        self.prev_focused_workspace
    }

    pub const fn last_closed_origin(&self) -> Option<LastClosedOrigin> {
        self.last_closed_origin
    }

    pub const fn is_lock_frozen(&self) -> bool {
        self.lock_frozen
    }

    pub fn has_closed_windows_cache(&self) -> bool {
        self.closed_windows_cache.is_some()
    }

    pub fn primary_monitor_key(&self) -> Option<MonitorKey> {
        self.monitor_order
            .iter()
            .copied()
            .find(|&mk| self.monitors.get(mk).is_some_and(|m| m.info.is_primary))
            .or_else(|| self.monitor_order.first().copied())
    }

    pub fn monitor_key_at_index_or_primary(&self, idx: usize) -> MonitorKey {
        self.monitor_order
            .get(idx)
            .copied()
            .or_else(|| self.primary_monitor_key())
            .unwrap_or_default()
    }

    pub fn resolve_assigned_monitor_for_name(&self, name: &LogicalWorkspaceName) -> MonitorKey {
        if let Some(&idx) = self.settings.force_assigned_workspaces.get(name) {
            self.monitor_key_at_index_or_primary(idx)
        } else if let Some(&(mk, _)) = self.preferred_monitors.get(name) {
            mk
        } else {
            self.workspaces
                .get(self.global_focus.workspace)
                .map(|w| w.monitor)
                .or_else(|| self.primary_monitor_key())
                .unwrap_or_default()
        }
    }

    /// Resolves the workspace owning a container (walking parent links up to `ContainerParent::Workspace`).
    pub fn container_workspace(&self, mut container: ContainerKey) -> Option<WorkspaceKey> {
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            match self.containers.get(container)?.parent {
                ContainerParent::Workspace(ws) => return Some(ws),
                ContainerParent::Container(parent) => container = parent,
            }
        }
        None
    }

    /// Resolves the workspace currently containing `window`, or `None` for global `NativeMinimized`/`Popup`.
    pub fn window_workspace(&self, window: WindowKey) -> Option<WorkspaceKey> {
        match self.windows.get(window)?.placement {
            WindowPlacement::Tiling { parent } => self.container_workspace(parent),
            WindowPlacement::Floating { workspace }
            | WindowPlacement::NativeFullscreen { workspace, .. }
            | WindowPlacement::NativeHiddenApp { workspace, .. } => Some(workspace),
            WindowPlacement::NativeMinimized { .. } | WindowPlacement::Popup => None,
        }
    }

    pub fn is_workspace_visible(&self, ws: WorkspaceKey) -> bool {
        self.workspaces
            .get(ws)
            .and_then(|w| self.monitors.get(w.monitor))
            .is_some_and(|m| m.visible_workspace == ws)
    }

    /// True iff `child` is structurally inhabited (`WindowLifeStatus::Alive`), ignoring transient
    /// `PendingClose` so `PendingClose` never alters `ContainerLifeStatus` or `I7` (TDD.md §3.1).
    pub(crate) fn is_child_structurally_inhabited(&self, child: TilingChild) -> bool {
        match child {
            TilingChild::Window(wk) => self.windows.get(wk).is_some_and(WindowNode::is_alive),
            TilingChild::Container(ck) => self.containers.get(ck).is_some_and(|c| {
                c.children
                    .iter()
                    .any(|&ch| self.is_child_structurally_inhabited(ch))
            }),
        }
    }

    /// True iff `child` is focusable/layout-inhabited (`Alive && !PendingClose`, TDD.md §3.1).
    pub fn is_child_inhabited(&self, child: TilingChild) -> bool {
        match child {
            TilingChild::Window(wk) => self
                .windows
                .get(wk)
                .is_some_and(WindowNode::is_focusable_inhabited),
            TilingChild::Container(ck) => self.containers.get(ck).is_some_and(|c| {
                !matches!(c.life_status, ContainerLifeStatus::DeadOrInvisible)
                    && c.children.iter().any(|&ch| self.is_child_inhabited(ch))
            }),
        }
    }

    /// Returns the index of the closest focusable-inhabited sibling of `own_index` inside `parent`
    /// in `dir` (matching upstream `TreeNodeEx.swift:131-138`).
    pub(crate) fn inhabited_sibling_index(
        &self,
        parent: ContainerKey,
        own_index: usize,
        dir: CardinalDirection,
    ) -> Option<usize> {
        let p_node = self.containers.get(parent)?;
        if dir.is_positive() {
            ((own_index + 1)..p_node.children.len())
                .find(|&i| self.is_child_inhabited(p_node.children[i]))
        } else {
            (0..own_index)
                .rev()
                .find(|&i| self.is_child_inhabited(p_node.children[i]))
        }
    }

    /// Resolves `child` transparently down through any `MustBeFlattened` containers to its sole
    /// inhabited descendant (`TreeNodeEx.swift:141-158`).
    pub(crate) fn resolved_through_must_be_flattened(
        &self,
        mut child: TilingChild,
    ) -> Option<TilingChild> {
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            match child {
                TilingChild::Window(wk) => {
                    return self
                        .windows
                        .get(wk)
                        .is_some_and(WindowNode::is_focusable_inhabited)
                        .then_some(child);
                }
                TilingChild::Container(ck) => {
                    let c = self.containers.get(ck)?;
                    match c.life_status {
                        ContainerLifeStatus::Alive => {
                            return self.is_child_inhabited(child).then_some(child);
                        }
                        ContainerLifeStatus::MustBeFlattened => {
                            let next = c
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
                            child = next;
                        }
                        ContainerLifeStatus::DeadOrInvisible => return None,
                    }
                }
            }
        }
        None
    }

    /// Walks up `parentsWithSelf` to find the closest `Alive` (or root) container with orientation
    /// matching `dir` (and optional `required_layout`) that has an inhabited sibling in `dir`
    /// (`TreeNodeEx.swift:103-128`).
    pub(crate) fn closest_parent_with_inhabited_in_direction(
        &self,
        start: TilingChild,
        dir: CardinalDirection,
        required_layout: Option<LayoutKind>,
    ) -> Option<(ContainerKey, usize, usize)> {
        let mut current = start;
        let mut parent = match current {
            TilingChild::Window(wk) => match self.windows.get(wk)?.placement {
                WindowPlacement::Tiling { parent } => parent,
                _ => return None,
            },
            TilingChild::Container(ck) => match self.containers.get(ck)?.parent {
                ContainerParent::Container(p) => p,
                ContainerParent::Workspace(_) => return None,
            },
        };

        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let p_node = self.containers.get(parent)?;
            let is_root = matches!(p_node.parent, ContainerParent::Workspace(_));
            if (is_root || p_node.life_status == ContainerLifeStatus::Alive)
                && required_layout.is_none_or(|req| p_node.layout == req)
                && p_node.orientation == dir.orientation()
            {
                let own_idx = p_node.children.iter().position(|&c| c == current)?;
                if let Some(neighbor_idx) = self.inhabited_sibling_index(parent, own_idx, dir) {
                    return Some((parent, own_idx, neighbor_idx));
                }
            }
            match p_node.parent {
                ContainerParent::Container(gp) => {
                    current = TilingChild::Container(parent);
                    parent = gp;
                }
                ContainerParent::Workspace(_) => return None,
            }
        }
        None
    }

    pub fn most_recent_focusable_window(&self, ws: WorkspaceKey) -> Option<WindowKey> {
        self.workspaces.get(ws).and_then(|ws_node| {
            ws_node.mru_windows.iter().copied().find(|&wk| {
                self.windows
                    .get(wk)
                    .is_some_and(WindowNode::is_focusable_inhabited)
            })
        })
    }

    /// Most recent inhabited tiling window inside `container` following `mru_order` recursively.
    pub fn most_recent_inhabited_tiling_window(
        &self,
        container: ContainerKey,
    ) -> Option<WindowKey> {
        let node = self.containers.get(container)?;
        for &child in &node.mru_order {
            match child {
                TilingChild::Window(wk) => {
                    if self
                        .windows
                        .get(wk)
                        .is_some_and(WindowNode::is_focusable_inhabited)
                    {
                        return Some(wk);
                    }
                }
                TilingChild::Container(ck) => {
                    if let Some(found) = self.most_recent_inhabited_tiling_window(ck) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    /// Resolves `(nearest_alive_tiling_parent, child_index)` transparently climbing past any
    /// `MustBeFlattened` or `DeadOrInvisible` containers (`TreeNodeEx.swift:31-40`, TDD.md §3.2 #5).
    pub fn nearest_alive_tiling_parent(&self, child: TilingChild) -> Option<(ContainerKey, usize)> {
        let mut current = child;
        let mut parent = match current {
            TilingChild::Window(wk) => match self.windows.get(wk)?.placement {
                WindowPlacement::Tiling { parent } => parent,
                _ => return None,
            },
            TilingChild::Container(ck) => match self.containers.get(ck)?.parent {
                ContainerParent::Container(p) => p,
                ContainerParent::Workspace(_) => return None,
            },
        };

        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let p_node = self.containers.get(parent)?;
            let is_root = matches!(p_node.parent, ContainerParent::Workspace(_));
            if is_root || p_node.life_status == ContainerLifeStatus::Alive {
                let idx = p_node.children.iter().position(|&c| c == current)?;
                return Some((parent, idx));
            }
            current = TilingChild::Container(parent);
            match p_node.parent {
                ContainerParent::Container(gp) => parent = gp,
                ContainerParent::Workspace(_) => return None,
            }
        }
        None
    }

    /// Resolves a container through any `MustBeFlattened`/`DeadOrInvisible` chain to the effective
    /// `Alive` (or root) container that should receive mutations/attachments (TDD.md §3.2 #5).
    pub fn resolve_alive_container(&self, mut container: ContainerKey) -> Option<ContainerKey> {
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let node = self.containers.get(container)?;
            if matches!(node.parent, ContainerParent::Workspace(_))
                || node.life_status == ContainerLifeStatus::Alive
            {
                return Some(container);
            }
            match node.parent {
                ContainerParent::Container(parent) => container = parent,
                ContainerParent::Workspace(_) => return Some(container),
            }
        }
        None
    }

    /// Computes `WEIGHT_AUTO` for a new child entering `parent` (TDD.md §3.3 #2):
    /// mean of inhabited siblings' weights, falling back to mean of all siblings' weights, else `1.0`.
    pub fn compute_auto_weight(&self, parent: ContainerKey) -> f64 {
        let Some(node) = self.containers.get(parent) else {
            return 1.0;
        };
        let mut inhabited_sum = 0.0;
        let mut inhabited_cnt = 0usize;
        let mut all_sum = 0.0;
        let mut all_cnt = 0usize;

        for &child in &node.children {
            let w = self.tiling_child_weight(child);
            all_sum += w;
            all_cnt += 1;
            if self.is_child_inhabited(child) {
                inhabited_sum += w;
                inhabited_cnt += 1;
            }
        }

        let avg = if inhabited_cnt > 0 {
            inhabited_sum / usize_to_f64(inhabited_cnt)
        } else if all_cnt > 0 {
            all_sum / usize_to_f64(all_cnt)
        } else {
            1.0
        };
        sanitize_weight(avg)
    }

    pub fn tiling_child_weight(&self, child: TilingChild) -> f64 {
        match child {
            TilingChild::Window(wk) => self
                .windows
                .get(wk)
                .map_or(1.0, |w| sanitize_weight(w.weight)),
            TilingChild::Container(ck) => self
                .containers
                .get(ck)
                .map_or(1.0, |c| sanitize_weight(c.weight)),
        }
    }

    pub(crate) fn set_tiling_child_weight(&mut self, child: TilingChild, weight: f64) {
        let safe = sanitize_weight(weight);
        match child {
            TilingChild::Window(wk) => {
                if let Some(w) = self.windows.get_mut(wk) {
                    w.weight = safe;
                }
            }
            TilingChild::Container(ck) => {
                if let Some(c) = self.containers.get_mut(ck) {
                    c.weight = safe;
                }
            }
        }
    }

    // --- Sealed Atomic Mutators ---

    /// Clears proactive `closed_windows_cache` on any explicit tree-mutating command or drag.
    pub fn reset_closed_windows_cache(&mut self) {
        self.closed_windows_cache = None;
    }

    pub fn clear_last_closed_origin(&mut self) {
        self.last_closed_origin = None;
    }

    pub fn has_pending_transitions(&self) -> bool {
        self.windows
            .values()
            .any(|w| w.pending_transition.is_some())
    }

    pub fn clear_pending_transition(&mut self, win: WindowKey) {
        if let Some(w_node) = self.windows.get_mut(win) {
            w_node.pending_transition = None;
        }
    }

    pub fn set_lock_frozen(&mut self, frozen: bool) {
        self.lock_frozen = frozen;
        if frozen {
            if self.closed_windows_cache.is_none() {
                self.snapshot_closed_windows_cache();
            }
        } else {
            self.repair_focus_if_invalid();
        }
    }

    /// Performs 3-way unlock reconciliation (TDD.md §6.4): clears `lock_frozen`, prunes `Dead`
    /// tombstones that disappeared during lock, restores any live handles present in
    /// `closed_windows_cache`, normalizes, and repairs focus.
    pub fn unlock_and_prune_dead_tombstones(
        &mut self,
        live_handles: &BTreeSet<PlatformWindowHandle>,
    ) {
        self.lock_frozen = false;
        let dead_windows: Vec<WindowKey> = self
            .windows
            .iter()
            .filter_map(|(wk, w)| matches!(w.life_status, WindowLifeStatus::Dead).then_some(wk))
            .collect();
        for wk in dead_windows {
            let _ = self.remove_window(wk);
        }
        for &handle in live_handles {
            if !self.window_by_handle.contains_key(&handle) {
                let _ = self.try_restore_from_closed_windows_cache(handle);
            }
        }
        self.normalize_all_workspaces();
        self.repair_focus_if_invalid();
    }

    /// Runs global normalization + visible-workspace layout (mirroring upstream `refresh_model`).
    pub fn refresh_model(&mut self) {
        self.normalize_all_workspaces();
        self.layout_all_visible_workspaces();
        self.repair_focus_if_invalid();
    }

    fn snapshot_closed_windows_cache(&mut self) {
        let mut snap = self.clone();
        snap.closed_windows_cache = None;
        self.closed_windows_cache = Some(Box::new(snap));
    }

    /// Ensures a workspace with `name` exists, creating it on `default_monitor` if missing.
    pub fn ensure_workspace_on_monitor(
        &mut self,
        name: &LogicalWorkspaceName,
        default_monitor: MonitorKey,
    ) -> WorkspaceKey {
        if let Some(&existing) = self.workspace_by_name.get(name) {
            return existing;
        }
        let target_mon = if self.monitors.contains_key(default_monitor) {
            default_monitor
        } else {
            self.primary_monitor_key().unwrap_or_default()
        };
        let work_area = self
            .monitors
            .get(target_mon)
            .map_or(Rect::new(0, 0, 1920, 1080), |m| m.info.work_area);
        let orientation = self
            .settings
            .default_root_orientation
            .resolve_for_rect(work_area);
        let layout = self.settings.default_root_layout;
        self.create_workspace_on_monitor(name.clone(), target_mon, orientation, layout)
    }

    fn is_valid_placement(&self, placement: WindowPlacement) -> bool {
        match placement {
            WindowPlacement::Tiling { parent } => self.containers.contains_key(parent),
            WindowPlacement::Floating { workspace }
            | WindowPlacement::NativeFullscreen { workspace, .. }
            | WindowPlacement::NativeHiddenApp { workspace, .. } => {
                self.workspaces.contains_key(workspace)
            }
            WindowPlacement::NativeMinimized { .. } | WindowPlacement::Popup => true,
        }
    }

    fn is_container_ancestor_of(&self, ancestor: ContainerKey, mut target: ContainerKey) -> bool {
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            if target == ancestor {
                return true;
            }
            match self.containers.get(target).map(|c| c.parent) {
                Some(ContainerParent::Container(p)) => target = p,
                _ => return false,
            }
        }
        false
    }

    /// Inserts a newly discovered window into `WorldState` at `placement`.
    ///
    /// Returns `None` without mutating state if `placement` references a non-existent container or
    /// workspace (`I1`–`I4`). When `placement` is `Tiling { parent }`, transparently resolves
    /// `parent` through any `MustBeFlattened`/`DeadOrInvisible` chain and assigns `WEIGHT_AUTO`.
    pub fn insert_window(
        &mut self,
        spec: NewWindowSpec,
        placement: WindowPlacement,
        focus_if_visible: bool,
    ) -> Option<WindowKey> {
        // If this platform handle is already tracked, return existing key cleanly.
        if let Some(&existing) = self.window_by_handle.get(&spec.handle) {
            return Some(existing);
        }

        let resolved_placement = match placement {
            WindowPlacement::Tiling { parent } => {
                let effective = self.resolve_alive_container(parent)?;
                WindowPlacement::Tiling { parent: effective }
            }
            other => {
                if !self.is_valid_placement(other) {
                    return None;
                }
                other
            }
        };

        let weight = match resolved_placement {
            WindowPlacement::Tiling { parent } => self.compute_auto_weight(parent),
            _ => 1.0,
        };

        let id = WindowId(self.next_window_id);
        self.next_window_id = self.next_window_id.saturating_add(1);

        let title_hydration = if spec.title.trim().is_empty() {
            TitleHydrationState::Unhydrated {
                detected_at: spec.detected_at,
            }
        } else {
            TitleHydrationState::Hydrated
        };

        let floating_rect = matches!(resolved_placement, WindowPlacement::Floating { .. })
            .then_some(spec.initial_rect);

        let win_key = self.windows.insert(WindowNode {
            id,
            platform_handle: Some(spec.handle),
            pid: spec.pid,
            process_start_time: spec.process_start_time,
            app_id: spec.app_id,
            app_name: spec.app_name,
            title: spec.title,
            placement: resolved_placement,
            life_status: WindowLifeStatus::Alive,
            weight,
            is_fullscreen: false,
            no_outer_gaps_in_fullscreen: false,
            is_user_manipulating: false,
            manageability: Manageability::Managed,
            title_hydration,
            pending_transition: None,
            floating_rect,
            last_virtual_rect: None,
            last_physical_rect: None,
            last_restore_rect: spec.initial_rect,
        });

        self.window_by_id.insert(id, win_key);
        self.window_by_handle.insert(spec.handle, win_key);
        self.attach_window_to_placement_lists(
            win_key,
            resolved_placement,
            None,
            MruPolicy::PromoteToFront,
        );

        if focus_if_visible
            && let Some(ws) = self.window_workspace(win_key)
            && ws == self.global_focus.workspace
        {
            self.global_focus.window = Some(win_key);
            self.promote_window_mru(win_key);
        }

        Some(win_key)
    }

    /// Creates a new child `ContainerNode` inside `parent` at `index` (enforcing `MustBeFlattened`
    /// transparency and `I1`/`I4`/`I6`).
    pub(crate) fn create_nested_container(
        &mut self,
        parent: ContainerKey,
        index: usize,
        orientation: Orientation,
        layout: LayoutKind,
        weight: f64,
        policy: MruPolicy,
    ) -> ContainerKey {
        let effective_parent = self.resolve_alive_container(parent).unwrap_or(parent);
        let ck = self.containers.insert(ContainerNode {
            parent: ContainerParent::Container(effective_parent),
            orientation,
            layout,
            weight: sanitize_weight(weight),
            children: SmallVec::new(),
            mru_order: SmallVec::new(),
            life_status: ContainerLifeStatus::Alive,
            last_virtual_rect: None,
            last_physical_rect: None,
        });
        self.attach_tiling_child_raw(
            effective_parent,
            TilingChild::Container(ck),
            Some(index),
            policy,
        );
        ck
    }

    /// Attaches `child` to `parent` (resolving `parent` through `MustBeFlattened`/`DeadOrInvisible`,
    /// TDD.md §3.2 #5).
    ///
    /// Internal-only: callers must have already detached `child` from any prior tiling parent.
    pub(crate) fn attach_tiling_child(
        &mut self,
        parent: ContainerKey,
        child: TilingChild,
        index: Option<usize>,
        policy: MruPolicy,
    ) {
        let Some(effective_parent) = self.resolve_alive_container(parent) else {
            return;
        };
        if let TilingChild::Container(ck) = child
            && self.is_container_ancestor_of(ck, effective_parent)
        {
            debug_assert!(false, "cycle prevented in attach_tiling_child");
            return;
        }
        debug_assert!(
            self.containers
                .get(effective_parent)
                .is_some_and(|c| matches!(c.parent, ContainerParent::Workspace(_))
                    || c.life_status == ContainerLifeStatus::Alive),
            "attach_tiling_child must never attach directly to a non-Alive container"
        );
        self.attach_tiling_child_raw(effective_parent, child, index, policy);
    }

    pub(crate) fn attach_tiling_child_raw(
        &mut self,
        parent: ContainerKey,
        child: TilingChild,
        index: Option<usize>,
        policy: MruPolicy,
    ) {
        if let TilingChild::Container(ck) = child
            && self.is_container_ancestor_of(ck, parent)
        {
            debug_assert!(false, "cycle prevented in attach_tiling_child_raw");
            return;
        }
        let Some(p_node) = self.containers.get_mut(parent) else {
            return;
        };
        let insert_at = index.map_or(p_node.children.len(), |i| i.min(p_node.children.len()));
        if !p_node.children.contains(&child) {
            p_node.children.insert(insert_at, child);
        }
        apply_mru_insert(&mut p_node.mru_order, child, policy);

        match child {
            TilingChild::Window(wk) => {
                if let Some(win) = self.windows.get_mut(wk) {
                    win.placement = WindowPlacement::Tiling { parent };
                }
            }
            TilingChild::Container(ck) => {
                if let Some(cont) = self.containers.get_mut(ck) {
                    cont.parent = ContainerParent::Container(parent);
                }
            }
        }

        if policy == MruPolicy::PromoteToFront {
            self.promote_container_ancestors_mru(parent);
        }

        if let Some(ws) = self.container_workspace(parent) {
            ws_key_mark_dirty(self, ws);
        }
    }

    fn promote_container_ancestors_mru(&mut self, mut child_ck: ContainerKey) {
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let Some(ContainerParent::Container(parent)) =
                self.containers.get(child_ck).map(|c| c.parent)
            else {
                break;
            };
            if let Some(p_node) = self.containers.get_mut(parent) {
                apply_mru_insert(
                    &mut p_node.mru_order,
                    TilingChild::Container(child_ck),
                    MruPolicy::PromoteToFront,
                );
            }
            child_ck = parent;
        }
    }

    /// Detaches `child` from its current tiling parent container, returning `(old_parent, old_index)`.
    pub(crate) fn detach_tiling_child(
        &mut self,
        child: TilingChild,
    ) -> Option<(ContainerKey, usize)> {
        let parent = match child {
            TilingChild::Window(wk) => match self.windows.get(wk)?.placement {
                WindowPlacement::Tiling { parent } => parent,
                _ => return None,
            },
            TilingChild::Container(ck) => match self.containers.get(ck)?.parent {
                ContainerParent::Container(parent) => parent,
                ContainerParent::Workspace(_) => return None,
            },
        };
        let p_node = self.containers.get_mut(parent)?;
        let idx = p_node.children.iter().position(|&c| c == child)?;
        p_node.children.remove(idx);
        p_node.mru_order.retain(|c| *c != child);
        if let Some(ws) = self.container_workspace(parent) {
            ws_key_mark_dirty(self, ws);
        }
        Some((parent, idx))
    }

    /// Moves a window atomically to `target_placement`, updating old/new placement lists,
    /// workspace `mru_windows`, and repairing `global_focus.window` if invalidated (`I3`, `I4`, `I8`).
    ///
    /// Returns `false` without mutating state if `win` or the target container/workspace is invalid.
    pub fn set_window_placement(
        &mut self,
        win: WindowKey,
        target_placement: WindowPlacement,
        index: Option<usize>,
        policy: MruPolicy,
    ) -> bool {
        if !self.windows.contains_key(win) {
            return false;
        }
        let resolved_target = match target_placement {
            WindowPlacement::Tiling { parent } => {
                let Some(effective) = self.resolve_alive_container(parent) else {
                    return false;
                };
                WindowPlacement::Tiling { parent: effective }
            }
            other => {
                if !self.is_valid_placement(other) {
                    return false;
                }
                other
            }
        };

        let old_ws = self.window_workspace(win);
        let old_mon_info = old_ws
            .and_then(|ws| self.workspaces.get(ws))
            .and_then(|w| self.monitors.get(w.monitor))
            .map(|m| m.info.clone());
        let old_placement = self.windows.get(win).map(|w| w.placement);
        if old_placement == Some(resolved_target) && index.is_none() {
            return true;
        }

        // Remove from old placement list and (if leaving workspace) old workspace MRU.
        self.detach_window_from_placement_lists(win);
        let new_ws = self.placement_workspace(resolved_target);
        let new_mon_info = new_ws
            .and_then(|ws| self.workspaces.get(ws))
            .and_then(|w| self.monitors.get(w.monitor))
            .map(|m| m.info.clone());
        if old_ws != new_ws
            && let Some(ows) = old_ws
            && let Some(ws_node) = self.workspaces.get_mut(ows)
        {
            ws_node.mru_windows.retain(|&w| w != win);
            ws_node.layout_dirty = true;
        }

        // Compute WEIGHT_AUTO when transitioning into a tiling container from another container/mode.
        if let WindowPlacement::Tiling { parent } = resolved_target {
            let weight = self.compute_auto_weight(parent);
            if let Some(w_node) = self.windows.get_mut(win) {
                w_node.weight = weight;
            }
        }

        if let Some(w_node) = self.windows.get_mut(win) {
            let was_tiling = matches!(w_node.placement, WindowPlacement::Tiling { .. });
            let is_tiling = matches!(resolved_target, WindowPlacement::Tiling { .. });
            w_node.placement = resolved_target;
            if matches!(resolved_target, WindowPlacement::Floating { .. }) {
                if w_node.floating_rect.is_none() {
                    w_node.floating_rect = w_node
                        .last_physical_rect
                        .or(w_node.last_virtual_rect)
                        .or(Some(w_node.last_restore_rect));
                }
                if let (Some(src), Some(dst), Some(cur)) =
                    (&old_mon_info, &new_mon_info, w_node.floating_rect)
                    && src.id != dst.id
                {
                    w_node.floating_rect = Some(transfer_floating_rect(cur, src, dst));
                }
            }
            if was_tiling && !is_tiling {
                w_node.last_virtual_rect = None;
                w_node.last_physical_rect = None;
            }
        }

        self.attach_window_to_placement_lists(win, resolved_target, index, policy);

        if let Some(nws) = new_ws {
            ws_key_mark_dirty(self, nws);
        }
        self.repair_focus_if_invalid();
        true
    }

    fn placement_workspace(&self, placement: WindowPlacement) -> Option<WorkspaceKey> {
        match placement {
            WindowPlacement::Tiling { parent } => self.container_workspace(parent),
            WindowPlacement::Floating { workspace }
            | WindowPlacement::NativeFullscreen { workspace, .. }
            | WindowPlacement::NativeHiddenApp { workspace, .. } => Some(workspace),
            WindowPlacement::NativeMinimized { .. } | WindowPlacement::Popup => None,
        }
    }

    fn detach_window_from_placement_lists(&mut self, win: WindowKey) {
        let Some(placement) = self.windows.get(win).map(|w| w.placement) else {
            return;
        };
        match placement {
            WindowPlacement::Tiling { .. } => {
                let _ = self.detach_tiling_child(TilingChild::Window(win));
            }
            WindowPlacement::Floating { workspace } => {
                if let Some(ws) = self.workspaces.get_mut(workspace) {
                    ws.floating_windows.retain(|&w| w != win);
                    ws.layout_dirty = true;
                }
            }
            WindowPlacement::NativeFullscreen { workspace, .. } => {
                if let Some(ws) = self.workspaces.get_mut(workspace) {
                    ws.native_fullscreen_windows.retain(|&w| w != win);
                    ws.layout_dirty = true;
                }
            }
            WindowPlacement::NativeHiddenApp { workspace, .. } => {
                if let Some(ws) = self.workspaces.get_mut(workspace) {
                    ws.native_hidden_app_windows.retain(|&w| w != win);
                    ws.layout_dirty = true;
                }
            }
            WindowPlacement::NativeMinimized { .. } => {
                self.minimized_windows.retain(|&w| w != win);
            }
            WindowPlacement::Popup => {
                self.popup_windows.retain(|&w| w != win);
            }
        }
    }

    fn attach_window_to_placement_lists(
        &mut self,
        win: WindowKey,
        placement: WindowPlacement,
        index: Option<usize>,
        policy: MruPolicy,
    ) {
        match placement {
            WindowPlacement::Tiling { parent } => {
                self.attach_tiling_child_raw(parent, TilingChild::Window(win), index, policy);
            }
            WindowPlacement::Floating { workspace } => {
                if let Some(ws) = self.workspaces.get_mut(workspace) {
                    if !ws.floating_windows.contains(&win) {
                        ws.floating_windows.push(win);
                    }
                    ws.layout_dirty = true;
                }
            }
            WindowPlacement::NativeFullscreen { workspace, .. } => {
                if let Some(ws) = self.workspaces.get_mut(workspace) {
                    if !ws.native_fullscreen_windows.contains(&win) {
                        ws.native_fullscreen_windows.push(win);
                    }
                    ws.layout_dirty = true;
                }
            }
            WindowPlacement::NativeHiddenApp { workspace, .. } => {
                if let Some(ws) = self.workspaces.get_mut(workspace) {
                    if !ws.native_hidden_app_windows.contains(&win) {
                        ws.native_hidden_app_windows.push(win);
                    }
                    ws.layout_dirty = true;
                }
            }
            WindowPlacement::NativeMinimized { .. } => {
                if !self.minimized_windows.contains(&win) {
                    self.minimized_windows.push(win);
                }
            }
            WindowPlacement::Popup => {
                if !self.popup_windows.contains(&win) {
                    self.popup_windows.push(win);
                }
            }
        }

        if let Some(ws_key) = self.placement_workspace(placement)
            && let Some(ws) = self.workspaces.get_mut(ws_key)
        {
            apply_mru_insert_vec(&mut ws.mru_windows, win, policy);
        }
    }

    /// Promotes `win` to front of its workspace `mru_windows` and every ancestor container's
    /// `mru_order` up to the workspace root.
    pub fn promote_window_mru(&mut self, win: WindowKey) {
        if let Some(ws_key) = self.window_workspace(win)
            && let Some(ws) = self.workspaces.get_mut(ws_key)
        {
            apply_mru_insert_vec(&mut ws.mru_windows, win, MruPolicy::PromoteToFront);
        }
        let Some(WindowPlacement::Tiling { mut parent }) =
            self.windows.get(win).map(|w| w.placement)
        else {
            return;
        };
        let mut child = TilingChild::Window(win);
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let Some(p_node) = self.containers.get_mut(parent) else {
                break;
            };
            apply_mru_insert(&mut p_node.mru_order, child, MruPolicy::PromoteToFront);
            match p_node.parent {
                ContainerParent::Container(gp) => {
                    child = TilingChild::Container(parent);
                    parent = gp;
                }
                ContainerParent::Workspace(_) => break,
            }
        }
    }

    /// Updates a window's tombstone status (`Alive` <-> `Invisible`), repairing focus if an
    /// active focused window becomes invisible and marking its workspace dirty for normalization.
    pub fn set_window_life_status(&mut self, win: WindowKey, status: WindowLifeStatus) {
        let Some(w_node) = self.windows.get_mut(win) else {
            return;
        };
        if w_node.life_status == status {
            return;
        }
        w_node.life_status = status;
        if let Some(ws) = self.window_workspace(win) {
            ws_key_mark_dirty(self, ws);
        }
        if status != WindowLifeStatus::Alive && self.global_focus.window == Some(win) {
            self.global_focus.window =
                self.most_recent_focusable_window(self.global_focus.workspace);
        }
    }

    /// Updates a window's [`Manageability`] state (`Managed`, `Clamped`, `Unmanageable`).
    pub fn set_window_manageability(&mut self, win: WindowKey, manageability: Manageability) {
        if let Some(w_node) = self.windows.get_mut(win) {
            w_node.manageability = manageability;
        }
    }

    /// Marks whether the user is actively dragging/resizing `win` (`GeometryState::UserManipulating`).
    pub fn set_window_user_manipulating(&mut self, win: WindowKey, manipulating: bool) {
        if let Some(w_node) = self.windows.get_mut(win) {
            w_node.is_user_manipulating = manipulating;
        }
    }

    /// Updates a floating window's cached frame and `last_restore_rect`.
    pub fn set_window_floating_rect(&mut self, win: WindowKey, rect: Rect) {
        if let Some(w_node) = self.windows.get_mut(win) {
            w_node.floating_rect = Some(rect);
            w_node.last_restore_rect = rect;
        }
    }

    /// Updates a window's cached title string.
    pub fn set_window_title(&mut self, win: WindowKey, title: String) {
        if let Some(w_node) = self.windows.get_mut(win) {
            w_node.title = title;
        }
    }

    /// Updates a window's title-hydration state (`Unhydrated` -> `Hydrated`).
    pub fn set_window_title_hydration(&mut self, win: WindowKey, state: TitleHydrationState) {
        if let Some(w_node) = self.windows.get_mut(win) {
            w_node.title_hydration = state;
        }
    }

    /// Marks `win` as `PendingClose`, saves `last_closed_origin` (when attached to a workspace),
    /// and immediately repairs `global_focus.window` to the next non-`PendingClose` MRU window (TDD.md §3.1).
    pub fn mark_pending_close(&mut self, win: WindowKey, deadline: SimInstant) {
        if !self.windows.contains_key(win) {
            return;
        }
        let ws = self.window_workspace(win);
        if let Some(ws) = ws {
            let rect = self
                .windows
                .get(win)
                .and_then(|w| {
                    w.last_virtual_rect
                        .or(w.floating_rect)
                        .or(w.last_physical_rect)
                })
                .unwrap_or_default();
            let (parent_container, child_index) = match self.windows.get(win).map(|w| w.placement) {
                Some(WindowPlacement::Tiling { parent }) => {
                    let idx = self
                        .containers
                        .get(parent)
                        .and_then(|c| {
                            c.children
                                .iter()
                                .position(|&ch| ch == TilingChild::Window(win))
                        })
                        .unwrap_or(0);
                    (Some(parent), idx)
                }
                _ => (None, 0),
            };
            if let Some(w_node) = self.windows.get_mut(win) {
                w_node.pending_transition = Some(PendingTransition::PendingClose { deadline });
            }
            self.last_closed_origin = Some(LastClosedOrigin {
                workspace: ws,
                rect,
                parent_container,
                child_index,
            });
            ws_key_mark_dirty(self, ws);
        } else if let Some(w_node) = self.windows.get_mut(win) {
            // Unparented windows (`NativeMinimized`) still record `PendingClose` so duplicate
            // `close --window-id` / `_NET_CLOSE_WINDOW` dispatches are guarded (`v0.4.0 M3`).
            w_node.pending_transition = Some(PendingTransition::PendingClose { deadline });
        }

        if self.global_focus.window == Some(win) {
            self.global_focus.window =
                self.most_recent_focusable_window(self.global_focus.workspace);
        }
    }

    /// Marks `win` as `PendingNativeFullscreen` (excluded from workspace hide/parking while
    /// transitioning, TDD.md §3.1).
    pub fn mark_pending_native_fullscreen(&mut self, win: WindowKey, deadline: SimInstant) {
        if let Some(w_node) = self.windows.get_mut(win) {
            w_node.pending_transition =
                Some(PendingTransition::PendingNativeFullscreen { deadline });
        }
    }

    /// Marks `win` as `PendingNativeMinimize` (excluded from workspace hide/parking while
    /// transitioning, TDD.md §3.1).
    pub fn mark_pending_native_minimize(&mut self, win: WindowKey, deadline: SimInstant) {
        if let Some(w_node) = self.windows.get_mut(win) {
            w_node.pending_transition = Some(PendingTransition::PendingNativeMinimize { deadline });
        }
    }

    /// Cancels expired `PendingTransition`s (e.g. if a "Save?" dialog kept a window alive).
    /// Returns `true` if any transition expired so the Brain can re-emit a layout plan (`C5`).
    pub fn expire_pending_transitions(&mut self, now: SimInstant) -> bool {
        let mut any_close_expired = false;
        let expired: Vec<WindowKey> = self
            .windows
            .iter()
            .filter_map(|(wk, w)| match w.pending_transition {
                Some(PendingTransition::PendingClose { deadline }) if now >= deadline => {
                    any_close_expired = true;
                    Some(wk)
                }
                Some(
                    PendingTransition::PendingNativeFullscreen { deadline }
                    | PendingTransition::PendingNativeMinimize { deadline },
                ) if now >= deadline => Some(wk),
                _ => None,
            })
            .collect();
        let any_expired = !expired.is_empty();
        for wk in expired {
            if let Some(w) = self.windows.get_mut(wk) {
                w.pending_transition = None;
            }
            if let Some(ws) = self.window_workspace(wk) {
                ws_key_mark_dirty(self, ws);
            }
        }
        if any_close_expired && self.global_focus.window.is_none() {
            self.repair_focus_if_invalid();
        }
        any_expired
    }

    /// Atomically remaps a window's OS handle (macOS `experimental-native-tabs` swap, `I3`),
    /// including any proactive `closed_windows_cache` snapshot (`H5`).
    pub fn remap_window_handle(
        &mut self,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    ) -> Option<WindowKey> {
        if old_handle == new_handle {
            return self.window_by_handle.get(&old_handle).copied();
        }
        if self.window_by_handle.contains_key(&new_handle) {
            return None;
        }
        let wk = self.window_by_handle.remove(&old_handle)?;
        if let Some(w_node) = self.windows.get_mut(wk) {
            w_node.platform_handle = Some(new_handle);
        }
        self.window_by_handle.insert(new_handle, wk);
        if let Some(cache) = self.closed_windows_cache.as_mut() {
            let _ = cache.remap_window_handle(old_handle, new_handle);
        }
        Some(wk)
    }

    /// Commits a tiling window drag-to-swap (same workspace) or cross-monitor drag-to-move
    /// (different visible workspace), matching upstream `moveWithMouse.swift:60-95` (`C3`).
    pub fn commit_tiling_mouse_drop(
        &mut self,
        dragged: WindowKey,
        target_ws: WorkspaceKey,
        drop_point: Point,
    ) -> bool {
        let Some(src_ws) = self.window_workspace(dragged) else {
            return false;
        };
        let Some(drag_node) = self.windows.get(dragged) else {
            return false;
        };
        if !matches!(drag_node.placement, WindowPlacement::Tiling { .. })
            || !drag_node.is_focusable_inhabited()
        {
            return false;
        }
        if !self.workspaces.contains_key(target_ws) || !self.is_workspace_visible(target_ws) {
            return false;
        }

        let target_root = self.workspaces[target_ws].root_tiling;
        let hit_target = self
            .find_tiling_window_at_point_ex(target_root, drop_point, false, false)
            .filter(|&t| t != dragged);

        if target_ws == src_ws {
            let Some(swap_target) = hit_target else {
                return false;
            };
            return self.swap_same_workspace_tiling_windows(dragged, swap_target, false);
        }

        // Cross-monitor drop onto another visible workspace: MOVE `dragged` onto `target_ws` (`C3`).
        let (target_parent, insert_idx) = if let Some(drop_target) = hit_target {
            if let Some((parent, _)) =
                self.nearest_alive_tiling_parent(TilingChild::Window(drop_target))
            {
                let orient = self.containers[parent].orientation;
                let direct_idx = self
                    .direct_child_index(parent, TilingChild::Window(drop_target))
                    .unwrap_or(self.containers[parent].children.len());
                let rect = self.windows[drop_target]
                    .last_physical_rect
                    .or(self.windows[drop_target].last_virtual_rect);
                let after = rect.is_some_and(|r| {
                    let c = r.center();
                    match orient {
                        Orientation::Horizontal => drop_point.x >= c.x,
                        Orientation::Vertical => drop_point.y >= c.y,
                    }
                });
                let idx = if after { direct_idx + 1 } else { direct_idx };
                (parent, Some(idx))
            } else {
                (target_root, Some(0))
            }
        } else {
            (target_root, Some(0))
        };

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();
        if let Some(w) = self.windows.get_mut(dragged) {
            w.is_fullscreen = false;
        }
        // Clear any existing WM fullscreen window on `target_ws` so `I9` holds post-drop.
        let target_mru: Vec<WindowKey> = self.workspaces[target_ws].mru_windows.clone();
        for w in target_mru {
            if let Some(node) = self.windows.get_mut(w)
                && node.is_fullscreen
            {
                node.is_fullscreen = false;
            }
        }

        let ok = self.set_window_placement(
            dragged,
            WindowPlacement::Tiling {
                parent: target_parent,
            },
            insert_idx,
            MruPolicy::PromoteToFront,
        );
        if !ok {
            return false;
        }
        let _ = self.focus_window(dragged, false);
        self.finalize_command();
        true
    }

    /// Swaps two inhabited tiling windows on the SAME workspace in place, preserving parents,
    /// indices, weights, and container MRU invariants (`I1`–`I10`).
    pub(crate) fn swap_same_workspace_tiling_windows(
        &mut self,
        win_a: WindowKey,
        win_b: WindowKey,
        swap_focus: bool,
    ) -> bool {
        if win_a == win_b {
            return false;
        }
        let (Some(ws_a), Some(ws_b)) = (self.window_workspace(win_a), self.window_workspace(win_b))
        else {
            return false;
        };
        if ws_a != ws_b {
            return false;
        }
        let (
            Some(WindowPlacement::Tiling { parent: p_a }),
            Some(WindowPlacement::Tiling { parent: p_b }),
        ) = (
            self.windows.get(win_a).map(|w| w.placement),
            self.windows.get(win_b).map(|w| w.placement),
        )
        else {
            return false;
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
            return false;
        };

        self.reset_closed_windows_cache();
        self.clear_last_closed_origin();
        if let Some(w) = self.windows.get_mut(win_a) {
            w.is_fullscreen = false;
        }
        if let Some(w) = self.windows.get_mut(win_b) {
            w.is_fullscreen = false;
        }

        let weight_a = self.windows[win_a].weight;
        let weight_b = self.windows[win_b].weight;
        self.windows[win_a].weight = weight_b;
        self.windows[win_b].weight = weight_a;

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

        if swap_focus {
            if self.global_focus.window == Some(win_a) {
                let _ = self.focus_window(win_b, false);
            } else {
                self.promote_window_mru(win_b);
            }
        } else {
            self.promote_window_mru(win_a);
        }
        ws_key_mark_dirty(self, ws_a);
        self.finalize_command();
        true
    }

    fn direct_child_index(&self, parent: ContainerKey, descendant: TilingChild) -> Option<usize> {
        let mut cur = descendant;
        let mut guard = 0usize;
        while guard <= self.containers.len() {
            guard += 1;
            let p = match cur {
                TilingChild::Window(wk) => match self.windows.get(wk)?.placement {
                    WindowPlacement::Tiling { parent } => parent,
                    _ => return None,
                },
                TilingChild::Container(ck) => match self.containers.get(ck)?.parent {
                    ContainerParent::Container(p) => p,
                    ContainerParent::Workspace(_) => return None,
                },
            };
            if p == parent {
                return self.containers[parent]
                    .children
                    .iter()
                    .position(|&c| c == cur);
            }
            cur = TilingChild::Container(p);
        }
        None
    }

    /// Updates a user-dragged floating window's rect and optionally reparents it onto `target_ws`
    /// (resolved from `final_rect.center()`) WITHOUT calling `transfer_floating_rect` so the OS-
    /// positioned coordinates and scale are never double-scaled or teleported (`H2`).
    pub fn reparent_floating_window_from_user_drag(
        &mut self,
        win: WindowKey,
        target_ws: WorkspaceKey,
        final_rect: Rect,
    ) -> bool {
        let Some(WindowPlacement::Floating { workspace: src_ws }) =
            self.windows.get(win).map(|w| w.placement)
        else {
            return false;
        };
        if !self.workspaces.contains_key(target_ws) {
            return false;
        }
        if let Some(node) = self.windows.get_mut(win) {
            node.floating_rect = Some(final_rect);
            node.last_restore_rect = final_rect;
        }
        if target_ws == src_ws {
            return true;
        }
        self.reset_closed_windows_cache();
        if let Some(ws) = self.workspaces.get_mut(src_ws) {
            ws.floating_windows.retain(|&w| w != win);
            ws.mru_windows.retain(|&w| w != win);
            ws.layout_dirty = true;
        }
        if let Some(node) = self.windows.get_mut(win) {
            node.placement = WindowPlacement::Floating {
                workspace: target_ws,
            };
        }
        if let Some(ws) = self.workspaces.get_mut(target_ws) {
            if !ws.floating_windows.contains(&win) {
                ws.floating_windows.push(win);
            }
            ws.mru_windows.retain(|&w| w != win);
            ws.mru_windows.insert(0, win);
            ws.layout_dirty = true;
        }
        if self.global_focus.window == Some(win) {
            if self.is_workspace_visible(target_ws) {
                self.global_focus.workspace = target_ws;
            } else {
                self.repair_focus_if_invalid();
            }
        }
        self.gc_and_sync_workspaces();
        true
    }

    /// Handles OS window disappearance with proactive `closed_windows_cache` and lock-freeze
    /// tombstoning (TDD.md §3.4).
    pub fn on_window_disappeared(&mut self, handle: PlatformWindowHandle) -> bool {
        let Some(&wk) = self.window_by_handle.get(&handle) else {
            return false;
        };
        let needs_snapshot = self.closed_windows_cache.as_ref().is_none_or(|snap| {
            self.window_by_handle
                .keys()
                .any(|live_h| !snap.window_by_handle.contains_key(live_h))
        });
        if needs_snapshot {
            self.snapshot_closed_windows_cache();
        }
        if self.lock_frozen {
            self.window_by_handle.remove(&handle);
            if let Some(w_node) = self.windows.get_mut(wk) {
                w_node.platform_handle = None;
                w_node.life_status = WindowLifeStatus::Dead;
            }
            if let Some(ws) = self.window_workspace(wk) {
                ws_key_mark_dirty(self, ws);
            }
            // During lock-freeze, `I8` permits `life_status != Alive` on `global_focus.window`.
            return true;
        }
        self.remove_window(wk)
    }

    /// Structurally restores a reappearing `handle` from proactive `closed_windows_cache` into
    /// the live `WorldState` without overwriting live monitors, erasing new windows, resurrecting
    /// other dead windows, or rewinding `next_window_id` (TDD.md §3.4, §6.4).
    pub fn try_restore_from_closed_windows_cache(&mut self, handle: PlatformWindowHandle) -> bool {
        if self.window_by_handle.contains_key(&handle) {
            return false;
        }
        let Some(plan) = self.extract_cached_restore_plan(handle) else {
            return false;
        };
        self.apply_cached_restore_plan(handle, plan)
    }

    fn extract_cached_restore_plan(
        &self,
        handle: PlatformWindowHandle,
    ) -> Option<CachedRestorePlan> {
        let snap = self.closed_windows_cache.as_ref()?;
        let &cached_wk = snap.window_by_handle.get(&handle)?;
        let cached_win = snap.windows.get(cached_wk)?;
        let cached_ws_key = snap.window_workspace(cached_wk);
        let (ws_name, monitor_id, root_layout, root_orient) = cached_ws_key
            .and_then(|ws_k| snap.workspaces.get(ws_k))
            .map_or((None, None, None, None), |ws| {
                let mon_id = snap.monitors.get(ws.monitor).map(|m| m.info.id.clone());
                let (rl, ro) = snap
                    .containers
                    .get(ws.root_tiling)
                    .map_or((LayoutKind::Tiles, Orientation::Horizontal), |r| {
                        (r.layout, r.orientation)
                    });
                (Some(ws.name.clone()), mon_id, Some(rl), Some(ro))
            });

        let cached_sibling_handles: Vec<PlatformWindowHandle> = match cached_win.placement {
            WindowPlacement::Tiling { parent } => snap
                .containers
                .get(parent)
                .map(|c| {
                    c.children
                        .iter()
                        .filter_map(|ch| match ch {
                            TilingChild::Window(w) if *w != cached_wk => {
                                snap.windows.get(*w).and_then(|wn| wn.platform_handle)
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };

        Some(CachedRestorePlan {
            win: cached_win.clone(),
            ws_name,
            monitor_id,
            root_layout,
            root_orient,
            sibling_handles: cached_sibling_handles,
        })
    }

    fn apply_cached_restore_plan(
        &mut self,
        handle: PlatformWindowHandle,
        plan: CachedRestorePlan,
    ) -> bool {
        let target_ws = plan.ws_name.as_ref().map(|name| {
            let preferred_mon = plan
                .monitor_id
                .as_deref()
                .and_then(|mid| {
                    self.monitor_order
                        .iter()
                        .copied()
                        .find(|&mk| self.monitors.get(mk).is_some_and(|m| m.info.id == mid))
                })
                .unwrap_or_else(|| self.resolve_assigned_monitor_for_name(name));
            self.ensure_workspace_on_monitor(name, preferred_mon)
        });

        let target_placement = match plan.win.placement {
            WindowPlacement::Tiling { .. } => {
                let ws = target_ws.unwrap_or(self.global_focus.workspace);
                let root = self.workspaces[ws].root_tiling;
                if self.containers[root].children.is_empty() {
                    if let Some(rl) = plan.root_layout {
                        self.containers[root].layout = rl;
                    }
                    if let Some(ro) = plan.root_orient {
                        self.containers[root].orientation = ro;
                    }
                }
                let matched_parent = plan.sibling_handles.iter().find_map(|sib_h| {
                    let &sib_wk = self.window_by_handle.get(sib_h)?;
                    if self.window_workspace(sib_wk) != Some(ws) {
                        return None;
                    }
                    self.nearest_alive_tiling_parent(TilingChild::Window(sib_wk))
                        .map(|(p, _)| p)
                });
                WindowPlacement::Tiling {
                    parent: matched_parent.unwrap_or(root),
                }
            }
            WindowPlacement::Floating { .. } => WindowPlacement::Floating {
                workspace: target_ws.unwrap_or(self.global_focus.workspace),
            },
            WindowPlacement::NativeFullscreen { restore_to, .. } => {
                WindowPlacement::NativeFullscreen {
                    workspace: target_ws.unwrap_or(self.global_focus.workspace),
                    restore_to,
                }
            }
            WindowPlacement::NativeHiddenApp { restore_to, .. } => {
                WindowPlacement::NativeHiddenApp {
                    workspace: target_ws.unwrap_or(self.global_focus.workspace),
                    restore_to,
                }
            }
            WindowPlacement::NativeMinimized { restore_to } => {
                WindowPlacement::NativeMinimized { restore_to }
            }
            WindowPlacement::Popup => WindowPlacement::Popup,
        };

        let spec = NewWindowSpec {
            handle,
            pid: plan.win.pid,
            process_start_time: plan.win.process_start_time,
            app_id: plan.win.app_id,
            app_name: plan.win.app_name,
            title: plan.win.title,
            initial_rect: plan.win.floating_rect.unwrap_or(plan.win.last_restore_rect),
            detected_at: SimInstant(0),
        };
        let Some(restored_wk) = self.insert_window(spec, target_placement, false) else {
            return false;
        };
        if let Some(w) = self.windows.get_mut(restored_wk) {
            w.weight = sanitize_weight(plan.win.weight);
            w.floating_rect = plan.win.floating_rect;
            w.last_restore_rect = plan.win.last_restore_rect;
            w.is_fullscreen = plan.win.is_fullscreen;
            w.no_outer_gaps_in_fullscreen = plan.win.no_outer_gaps_in_fullscreen;
            w.title_hydration = plan.win.title_hydration;
        }
        if let Some(ws) = target_ws {
            ws_key_mark_dirty(self, ws);
        }
        self.repair_focus_if_invalid();
        true
    }

    /// Removes `win` permanently from `WorldState`, cleaning indices, placement lists, workspace
    /// MRU, and repairing `global_focus.window` (`I3`, `I4`, `I8`).
    pub fn remove_window(&mut self, win: WindowKey) -> bool {
        if !self.windows.contains_key(win) {
            return false;
        }
        let ws = self.window_workspace(win);
        self.detach_window_from_placement_lists(win);
        if let Some(ws_key) = ws
            && let Some(ws_node) = self.workspaces.get_mut(ws_key)
        {
            ws_node.mru_windows.retain(|&w| w != win);
            ws_node.layout_dirty = true;
        }
        if let Some(removed) = self.windows.remove(win) {
            self.window_by_id.remove(&removed.id);
            if let Some(handle) = removed.platform_handle {
                self.window_by_handle.remove(&handle);
            }
        }
        if self.global_focus.window == Some(win) {
            self.global_focus.window =
                self.most_recent_focusable_window(self.global_focus.workspace);
        }
        self.repair_focus_if_invalid();
        true
    }

    /// Moves a workspace to `target_monitor`, ensuring the source monitor never becomes empty
    /// and honors `prev_visible_workspace` / workspace MRU (`I5`, `I10`, TDD.md §3.4).
    pub fn reparent_workspace(&mut self, ws: WorkspaceKey, target_monitor: MonitorKey) {
        let Some(old_monitor) = self.workspaces.get(ws).map(|w| w.monitor) else {
            return;
        };
        if old_monitor == target_monitor || !self.monitors.contains_key(target_monitor) {
            return;
        }

        // Always use `get_stub_workspace` whenever `ws` is `old_monitor`'s visible workspace
        // (honoring `prev_visible_workspace`, MRU order, and free numeric stub fallback).
        let old_is_visible = self
            .monitors
            .get(old_monitor)
            .is_some_and(|m| m.visible_workspace == ws);
        let replacement_ws = if old_is_visible {
            Some(self.get_stub_workspace(old_monitor, Some(ws)))
        } else {
            None
        };

        if let Some(old_mon) = self.monitors.get_mut(old_monitor) {
            old_mon.workspaces.retain(|&w| w != ws);
            old_mon.workspace_mru.retain(|&w| w != ws);
            if old_mon.prev_visible_workspace == Some(ws) {
                old_mon.prev_visible_workspace = None;
            }
            if let Some(stub) = replacement_ws {
                old_mon.visible_workspace = stub;
                apply_mru_insert_vec(&mut old_mon.workspace_mru, stub, MruPolicy::PromoteToFront);
            }
        }

        let old_wa = self.monitors.get(old_monitor).map(|m| m.info.work_area);
        let new_wa = self.monitors.get(target_monitor).map(|m| m.info.work_area);
        if let Some(ws_node) = self.workspaces.get_mut(ws) {
            ws_node.monitor = target_monitor;
            ws_node.layout_dirty = true;
        }
        if old_wa
            .zip(new_wa)
            .is_some_and(|(o, n)| DefaultRootOrientation::auto_axis_changed(o, n))
        {
            self.sync_auto_root_orientation(ws);
        }
        if let Some(dst_mon) = self.monitors.get_mut(target_monitor) {
            if !dst_mon.workspaces.contains(&ws) {
                dst_mon.workspaces.push(ws);
            }
            if self.global_focus.workspace == ws && dst_mon.visible_workspace != ws {
                dst_mon.prev_visible_workspace = Some(dst_mon.visible_workspace);
                dst_mon.visible_workspace = ws;
                apply_mru_insert_vec(&mut dst_mon.workspace_mru, ws, MruPolicy::PromoteToFront);
            } else {
                apply_mru_insert_vec(&mut dst_mon.workspace_mru, ws, MruPolicy::PreservePosition);
            }
        }

        self.repair_focus_if_invalid();
    }

    /// Focuses `ws` on its monitor and updates `global_focus`, `prev_focused_workspace`,
    /// `prev_visible_workspace`, and per-monitor `workspace_mru`.
    pub fn focus_workspace(&mut self, ws: WorkspaceKey) -> bool {
        let Some(mon_key) = self.workspaces.get(ws).map(|w| w.monitor) else {
            return false;
        };
        let already_visible = self
            .monitors
            .get(mon_key)
            .is_some_and(|m| m.visible_workspace == ws);
        if self.global_focus.workspace == ws && already_visible {
            if let Some(mon) = self.monitors.get_mut(mon_key) {
                apply_mru_insert_vec(&mut mon.workspace_mru, ws, MruPolicy::PromoteToFront);
            }
            return true;
        }
        if self.global_focus.workspace != ws {
            self.prev_focused_workspace = Some(self.global_focus.workspace);
        }
        if let Some(mon) = self.monitors.get_mut(mon_key) {
            if mon.visible_workspace != ws {
                mon.prev_visible_workspace = Some(mon.visible_workspace);
                mon.visible_workspace = ws;
            }
            apply_mru_insert_vec(&mut mon.workspace_mru, ws, MruPolicy::PromoteToFront);
        }
        self.global_focus = GlobalFocus {
            workspace: ws,
            window: self.most_recent_focusable_window(ws),
        };
        ws_key_mark_dirty(self, ws);
        true
    }

    /// Focuses `win`, rejecting global `NativeMinimized` and `Popup` placements (`I8`, exit `2`).
    pub fn focus_window(&mut self, win: WindowKey, allow_non_alive: bool) -> bool {
        let Some(w_node) = self.windows.get(win) else {
            return false;
        };
        if !allow_non_alive && !w_node.is_focusable_inhabited() {
            return false;
        }
        let Some(ws) = self.window_workspace(win) else {
            // `NativeMinimized` and `Popup` are workspace-less -> forbidden by `I8`.
            return false;
        };
        let _ = self.focus_workspace(ws);
        self.global_focus.window = Some(win);
        self.promote_window_mru(win);
        ws_key_mark_dirty(self, ws);
        true
    }

    /// Synchronizes monitor topology (hotplug, unplug, and 0-display fallback preserving `I5`/`I10`).
    ///
    /// Adopts orphaned workspaces onto newly added monitors (preventing spurious empty stub
    /// workspaces when leaving 0-display fallback) and re-applies `force_assigned_workspaces`.
    #[allow(clippy::too_many_lines)]
    pub fn sync_monitors(&mut self, new_monitors: Vec<MonitorInfo>) {
        let desired: Vec<(MonitorInfo, bool)> = if new_monitors.is_empty() {
            vec![(synthetic_fallback_monitor_info(), true)]
        } else {
            new_monitors.into_iter().map(|m| (m, false)).collect()
        };

        let mut matched_existing: BTreeSet<MonitorKey> = BTreeSet::new();
        let mut desired_matches: Vec<(MonitorInfo, bool, Option<MonitorKey>)> =
            Vec::with_capacity(desired.len());

        for (info, is_virtual) in desired {
            let existing = self.monitor_order.iter().copied().find(|&mk| {
                !matched_existing.contains(&mk)
                    && self.monitors.get(mk).is_some_and(|m| {
                        m.info.id == info.id && m.is_virtual_fallback == is_virtual
                    })
            });
            if let Some(mk) = existing {
                matched_existing.insert(mk);
            }
            desired_matches.push((info, is_virtual, existing));
        }

        // Prioritize virtual fallback monitors first, then previously primary orphans, for
        // adoption by unmatched incoming monitors (preferring incoming `is_primary == true`
        // so bootstrap/0-display workspaces like "1" and blank persistent workspaces land on main).
        let mut removable_monitors: Vec<MonitorKey> = self
            .monitor_order
            .iter()
            .copied()
            .filter(|mk| !matched_existing.contains(mk))
            .collect();
        removable_monitors.sort_by_key(|&mk| {
            let is_virt = self.monitors.get(mk).is_some_and(|m| m.is_virtual_fallback);
            let was_primary = self.monitors.get(mk).is_some_and(|m| m.info.is_primary);
            (!is_virt, !was_primary)
        });
        // A temporary manual move ends when its destination disappears.
        if !self.preferred_monitors.is_empty() {
            let unchanged: BTreeSet<_> = desired_matches
                .iter()
                .filter_map(|(info, _, existing)| {
                    let mk = (*existing)?;
                    (self.monitors[mk].info.preference_id() == info.preference_id()).then_some(mk)
                })
                .collect();
            self.preferred_monitors.retain(|name, _| {
                self.workspace_by_name
                    .get(name)
                    .is_none_or(|&ws| unchanged.contains(&self.workspaces[ws].monitor))
            });
        }
        let mut orphan_iter = removable_monitors.into_iter();

        let mut adopt_slot: Vec<Option<MonitorKey>> = vec![None; desired_matches.len()];
        let mut unmatched_order: Vec<usize> = (0..desired_matches.len())
            .filter(|&i| desired_matches[i].2.is_none())
            .collect();
        // Match incoming primary monitor(s) to orphans first while preserving input order.
        unmatched_order.sort_by_key(|&i| !desired_matches[i].0.is_primary);
        for i in unmatched_order {
            adopt_slot[i] = orphan_iter.next();
        }

        let mut new_order: Vec<MonitorKey> = Vec::with_capacity(desired_matches.len());
        let mut fresh_new_monitors: Vec<(MonitorKey, WorkspaceKey)> = Vec::new();
        for (i, (info, is_virtual, existing)) in desired_matches.into_iter().enumerate() {
            if let Some(mk) = existing {
                let mut ws_to_sync: Vec<WorkspaceKey> = Vec::new();
                if let Some(mon) = self.monitors.get_mut(mk) {
                    let old_wa = mon.info.work_area;
                    let new_wa = info.work_area;
                    let auto_axis_flipped = self.settings.default_root_orientation
                        == DefaultRootOrientation::Auto
                        && DefaultRootOrientation::auto_axis_changed(old_wa, new_wa);
                    mon.info = info;
                    for &ws in &mon.workspaces {
                        if let Some(w) = self.workspaces.get_mut(ws) {
                            w.layout_dirty = true;
                        }
                        if auto_axis_flipped {
                            ws_to_sync.push(ws);
                        }
                    }
                }
                for ws in ws_to_sync {
                    self.sync_auto_root_orientation(ws);
                }
                new_order.push(mk);
            } else if let Some(old_mk) = adopt_slot[i] {
                let adopted = self.replace_monitor_adopting_workspaces(old_mk, info, is_virtual);
                new_order.push(adopted);
            } else {
                let ws_name = self.next_unused_numeric_workspace_name();
                let mk = self.insert_monitor_with_initial_workspace(info, is_virtual, ws_name);
                new_order.push(mk);
                if let Some(vis) = self.monitors.get(mk).map(|m| m.visible_workspace) {
                    fresh_new_monitors.push((mk, vis));
                }
            }
        }

        let survivor = new_order
            .iter()
            .copied()
            .find(|&mk| self.monitors.get(mk).is_some_and(|m| m.info.is_primary))
            .or_else(|| new_order.first().copied())
            .unwrap_or_default();

        for old_mk in orphan_iter {
            self.drain_removed_monitor_into(old_mk, survivor);
        }

        self.monitor_order = new_order;
        self.sync_preferred_monitors();
        self.instantiate_configured_workspaces();
        // If a newly added monitor still visibly shows an unconfigured empty placeholder > an
        // existing empty invisible workspace (e.g. KWin replacing bootstrap with [secondary, primary]
        // when 2..9 live on primary), swap it to that workspace so secondary gets "2", not "10".
        for (mk, cur_ws) in fresh_new_monitors {
            if cur_ws == self.global_focus.workspace
                || self
                    .monitors
                    .get(mk)
                    .is_none_or(|m| m.visible_workspace != cur_ws)
                || !self.is_workspace_effectively_empty(cur_ws)
            {
                continue;
            }
            let Some(cur_name) = self.workspaces.get(cur_ws).map(|w| w.name.clone()) else {
                continue;
            };
            if self
                .settings
                .force_assigned_workspaces
                .contains_key(&cur_name)
                || self.preferred_monitors.contains_key(&cur_name)
                || self.settings.persistent_workspaces.contains(&cur_name)
            {
                continue;
            }
            if let Some((better_ws, better_name)) = self.find_empty_invisible_stub(Some(cur_ws))
                && better_name < cur_name
            {
                self.move_invisible_workspace_to_monitor(better_ws, mk);
                if let Some(mon) = self.monitors.get_mut(mk) {
                    mon.visible_workspace = better_ws;
                    mon.workspaces.retain(|&w| w != cur_ws);
                    mon.workspace_mru.retain(|&w| w != cur_ws);
                    if mon.prev_visible_workspace == Some(cur_ws) {
                        mon.prev_visible_workspace = None;
                    }
                    apply_mru_insert_vec(
                        &mut mon.workspace_mru,
                        better_ws,
                        MruPolicy::PromoteToFront,
                    );
                }
                if self.prev_focused_workspace == Some(cur_ws) {
                    self.prev_focused_workspace = None;
                }
                let _ = self.workspace_by_name.remove(&cur_name);
                if let Some(ws_node) = self.workspaces.remove(cur_ws) {
                    let _ = self.containers.remove(ws_node.root_tiling);
                }
            }
        }
        self.repair_focus_if_invalid();
    }

    fn replace_monitor_adopting_workspaces(
        &mut self,
        old_mk: MonitorKey,
        info: MonitorInfo,
        is_virtual_fallback: bool,
    ) -> MonitorKey {
        let Some(old_node) = self.monitors.remove(old_mk) else {
            let ws_name = self.next_unused_numeric_workspace_name();
            return self.insert_monitor_with_initial_workspace(info, is_virtual_fallback, ws_name);
        };
        let axis_changed =
            DefaultRootOrientation::auto_axis_changed(old_node.info.work_area, info.work_area);
        let new_mk = self.monitors.insert(MonitorNode {
            info,
            is_virtual_fallback,
            workspaces: old_node.workspaces.clone(),
            workspace_mru: old_node.workspace_mru,
            visible_workspace: old_node.visible_workspace,
            prev_visible_workspace: old_node.prev_visible_workspace,
        });
        for ws in old_node.workspaces {
            if let Some(ws_node) = self.workspaces.get_mut(ws) {
                ws_node.monitor = new_mk;
                ws_node.layout_dirty = true;
            }
            if axis_changed {
                self.sync_auto_root_orientation(ws);
            }
        }
        new_mk
    }

    fn drain_removed_monitor_into(&mut self, old_mk: MonitorKey, survivor: MonitorKey) {
        let Some(old_node) = self.monitors.remove(old_mk) else {
            return;
        };
        let axis_changed = self.monitors.get(survivor).is_some_and(|m| {
            DefaultRootOrientation::auto_axis_changed(old_node.info.work_area, m.info.work_area)
        });
        for ws in old_node.workspaces {
            if let Some(ws_node) = self.workspaces.get_mut(ws) {
                ws_node.monitor = survivor;
                ws_node.layout_dirty = true;
            }
            if axis_changed {
                self.sync_auto_root_orientation(ws);
            }
            if let Some(dst) = self.monitors.get_mut(survivor) {
                if !dst.workspaces.contains(&ws) {
                    dst.workspaces.push(ws);
                }
                apply_mru_insert_vec(&mut dst.workspace_mru, ws, MruPolicy::InsertAtBack);
            }
        }
    }

    /// Moves an invisible workspace to `target_monitor` without touching `global_focus` or
    /// running `repair_focus_if_invalid()`, so `get_stub_workspace` stays safe mid-transition.
    fn move_invisible_workspace_to_monitor(
        &mut self,
        ws: WorkspaceKey,
        target_monitor: MonitorKey,
    ) {
        debug_assert!(!self.is_workspace_visible(ws));
        let Some(old_monitor) = self.workspaces.get(ws).map(|w| w.monitor) else {
            return;
        };
        if old_monitor == target_monitor || !self.monitors.contains_key(target_monitor) {
            return;
        }
        let axis_changed = self
            .monitors
            .get(old_monitor)
            .zip(self.monitors.get(target_monitor))
            .is_some_and(|(src, dst)| {
                DefaultRootOrientation::auto_axis_changed(src.info.work_area, dst.info.work_area)
            });
        if let Some(old_mon) = self.monitors.get_mut(old_monitor) {
            old_mon.workspaces.retain(|&w| w != ws);
            old_mon.workspace_mru.retain(|&w| w != ws);
            if old_mon.prev_visible_workspace == Some(ws) {
                old_mon.prev_visible_workspace = None;
            }
        }
        if let Some(ws_node) = self.workspaces.get_mut(ws) {
            ws_node.monitor = target_monitor;
            ws_node.layout_dirty = true;
        }
        if axis_changed {
            self.sync_auto_root_orientation(ws);
        }
        if let Some(dst_mon) = self.monitors.get_mut(target_monitor) {
            if !dst_mon.workspaces.contains(&ws) {
                dst_mon.workspaces.push(ws);
            }
            apply_mru_insert_vec(&mut dst_mon.workspace_mru, ws, MruPolicy::PreservePosition);
        }
    }

    /// Selects a replacement workspace for `monitor` (TDD.md §3.4):
    /// 1. `prev_visible_workspace` if invisible, on monitor, not force-assigned, not `excluding`;
    /// 2. MRU invisible workspace on monitor (not `excluding`);
    /// 3. First existing empty, invisible, non-force-assigned, non-focused workspace (not `excluding`)
    ///    in natural `LogicalWorkspaceName` order (preferring one that is not its donor monitor's
    ///    `prev_visible_workspace`), moved without disturbing `global_focus`;
    /// 4. First positive integer `"1", "2", ...` that is unused, non-persistent, and not force-assigned.
    pub fn get_stub_workspace(
        &mut self,
        monitor: MonitorKey,
        excluding: Option<WorkspaceKey>,
    ) -> WorkspaceKey {
        if let Some(mon) = self.monitors.get(monitor) {
            if let Some(prev) = mon.prev_visible_workspace
                && Some(prev) != excluding
                && prev != mon.visible_workspace
                && mon.workspaces.contains(&prev)
                && self.workspaces.get(prev).is_some_and(|w| {
                    !self
                        .settings
                        .force_assigned_workspaces
                        .contains_key(&w.name)
                })
            {
                return prev;
            }
            if let Some(&candidate) = mon
                .workspace_mru
                .iter()
                .find(|&&wk| Some(wk) != excluding && wk != mon.visible_workspace)
            {
                return candidate;
            }
        }

        if let Some(existing) = self.find_empty_invisible_stub(excluding) {
            self.move_invisible_workspace_to_monitor(existing.0, monitor);
            return existing.0;
        }

        // Step 4: create the first unused non-persistent, non-force-assigned numeric workspace.
        for n in 1u64.. {
            let name = default_workspace_name_u64(n);
            if self.settings.persistent_workspaces.contains(&name)
                || self.settings.force_assigned_workspaces.contains_key(&name)
                || self.preferred_monitors.contains_key(&name)
                || self.workspace_by_name.contains_key(&name)
            {
                continue;
            }
            return self.ensure_workspace_on_monitor(&name, monitor);
        }
        unreachable!("infinite positive integer sequence always yields a stub workspace")
    }

    fn find_empty_invisible_stub(
        &self,
        excluding: Option<WorkspaceKey>,
    ) -> Option<(WorkspaceKey, LogicalWorkspaceName)> {
        let mut fallback_prev_visible = None;
        for (name, &existing) in &self.workspace_by_name {
            if Some(existing) == excluding
                || existing == self.global_focus.workspace
                || self.settings.force_assigned_workspaces.contains_key(name)
                || self.preferred_monitors.contains_key(name)
                || self.is_workspace_visible(existing)
                || !self.is_workspace_effectively_empty(existing)
            {
                continue;
            }
            let is_donor_prev = self.workspaces.get(existing).is_some_and(|w| {
                self.monitors
                    .get(w.monitor)
                    .is_some_and(|m| m.prev_visible_workspace == Some(existing))
            });
            if is_donor_prev {
                fallback_prev_visible.get_or_insert((existing, name.clone()));
                continue;
            }
            return Some((existing, name.clone()));
        }
        fallback_prev_visible
    }

    /// True if workspace contains zero windows (tiling, floating, fullscreen, or hidden-app).
    pub fn is_workspace_effectively_empty(&self, ws: WorkspaceKey) -> bool {
        self.workspaces
            .get(ws)
            .is_some_and(|w| w.mru_windows.is_empty())
    }

    /// Instantiates force-assigned + persistent workspaces and GCs empty, non-persistent,
    /// invisible, unfocused workspaces (TDD.md §3.4).
    pub fn gc_and_sync_workspaces(&mut self) {
        self.instantiate_configured_workspaces();

        let gc_candidates: Vec<WorkspaceKey> = self
            .workspaces
            .iter()
            .filter_map(|(wk, ws)| {
                let is_persistent = self.settings.persistent_workspaces.contains(&ws.name);
                let is_forced = self
                    .settings
                    .force_assigned_workspaces
                    .contains_key(&ws.name);
                let is_visible = self.is_workspace_visible(wk);
                let is_focused = self.global_focus.workspace == wk;
                let mon_has_other = self
                    .monitors
                    .get(ws.monitor)
                    .is_some_and(|m| m.workspaces.len() > 1);
                if !is_persistent
                    && !is_forced
                    && !is_visible
                    && !is_focused
                    && mon_has_other
                    && ws.mru_windows.is_empty()
                {
                    Some(wk)
                } else {
                    None
                }
            })
            .collect();

        for wk in gc_candidates {
            self.delete_empty_unfocused_workspace(wk);
        }
    }

    fn delete_empty_unfocused_workspace(&mut self, ws: WorkspaceKey) {
        let Some(ws_node) = self.workspaces.get(ws) else {
            return;
        };
        if !ws_node.mru_windows.is_empty()
            || self.is_workspace_visible(ws)
            || self.global_focus.workspace == ws
        {
            return;
        }
        let mon_key = ws_node.monitor;
        if self
            .monitors
            .get(mon_key)
            .is_none_or(|m| m.workspaces.len() <= 1)
        {
            return;
        }
        let root_c = ws_node.root_tiling;
        let name = ws_node.name.clone();

        // Collect all containers under `root_c` (empty workspace may still have empty sub-containers pre-norm).
        let mut stack = vec![root_c];
        let mut to_remove = Vec::new();
        while let Some(ck) = stack.pop() {
            to_remove.push(ck);
            if let Some(c) = self.containers.get(ck) {
                for &ch in &c.children {
                    if let TilingChild::Container(sub) = ch {
                        stack.push(sub);
                    }
                }
            }
        }
        for ck in to_remove {
            self.containers.remove(ck);
        }

        if let Some(mon) = self.monitors.get_mut(mon_key) {
            mon.workspaces.retain(|&w| w != ws);
            mon.workspace_mru.retain(|&w| w != ws);
            if mon.prev_visible_workspace == Some(ws) {
                mon.prev_visible_workspace = None;
            }
        }
        if self.prev_focused_workspace == Some(ws) {
            self.prev_focused_workspace = None;
        }
        self.workspace_by_name.remove(&name);
        self.workspaces.remove(ws);
    }

    /// Upstream `smart_layout_at_startup`: roots with `<= 3` children get `Tiles`, else `Accordion`.
    pub fn apply_smart_layout_at_startup(&mut self) {
        let ws_keys: Vec<WorkspaceKey> = self.workspaces.keys().collect();
        for ws in ws_keys {
            let Some(root) = self.workspaces.get(ws).map(|w| w.root_tiling) else {
                continue;
            };
            if let Some(c) = self.containers.get_mut(root)
                && !c.children.is_empty()
            {
                c.layout = if c.children.len() <= 3 {
                    LayoutKind::Tiles
                } else {
                    LayoutKind::Accordion
                };
            }
            ws_key_mark_dirty(self, ws);
        }
    }

    pub(crate) fn repair_focus_if_invalid(&mut self) {
        let ws_valid = self
            .workspaces
            .get(self.global_focus.workspace)
            .and_then(|w| self.monitors.get(w.monitor))
            .is_some_and(|m| m.visible_workspace == self.global_focus.workspace);

        if !ws_valid
            && let Some(primary) = self.primary_monitor_key()
            && let Some(vis) = self.monitors.get(primary).map(|m| m.visible_workspace)
        {
            self.global_focus.workspace = vis;
        }

        let win_valid = self.global_focus.window.is_some_and(|wk| {
            self.windows.get(wk).is_some_and(|w| {
                self.window_workspace(wk) == Some(self.global_focus.workspace)
                    && !w.is_pending_close()
                    && (self.lock_frozen || w.life_status != WindowLifeStatus::Dead)
            })
        });

        if !win_valid {
            self.global_focus.window =
                self.most_recent_focusable_window(self.global_focus.workspace);
        }
    }

    fn next_unused_numeric_workspace_name(&self) -> LogicalWorkspaceName {
        for n in 1u64.. {
            let candidate = default_workspace_name_u64(n);
            if !self.workspace_by_name.contains_key(&candidate)
                && !self.preferred_monitors.contains_key(&candidate)
                && !self.settings.persistent_workspaces.contains(&candidate)
                && !self
                    .settings
                    .force_assigned_workspaces
                    .contains_key(&candidate)
            {
                return candidate;
            }
        }
        unreachable!("infinite positive integer sequence always yields an unused workspace name")
    }

    // --- Executable Structural Invariants I1-I10 (TDD.md §3.1) ---

    /// Verifies ALL 10 structural invariants (`I1`–`I10`) against live `WorldState`.
    ///
    /// Panics with a diagnostic pinpointing the exact violated invariant and offending key.
    pub fn assert_invariants(&self, check_post_normalize: bool, check_post_layout: bool) {
        self.assert_i1_i2_container_tree();
        self.assert_i3_window_partition_and_bijections();
        self.assert_i4_mru_permutations();
        self.assert_i5_i10_monitor_workspace_partition();
        self.assert_i6_weight_positivity();
        if check_post_normalize {
            self.assert_i7_post_normalization_tightness();
        }
        self.assert_i8_focus_validity();
        if check_post_layout {
            self.assert_i9_fullscreen_uniqueness();
        }
    }

    fn assert_i1_i2_container_tree(&self) {
        let mut visited_containers: BTreeSet<ContainerKey> = BTreeSet::new();

        for (ws_key, ws) in &self.workspaces {
            let root = ws.root_tiling;
            assert!(
                self.containers.contains_key(root),
                "I2 violation: workspace {ws_key:?} root_tiling {root:?} missing from containers arena"
            );
            assert_eq!(
                self.containers[root].parent,
                ContainerParent::Workspace(ws_key),
                "I1 violation: root container {root:?} parent mismatch"
            );

            let mut stack = vec![root];
            while let Some(ck) = stack.pop() {
                assert!(
                    visited_containers.insert(ck),
                    "I2 violation: container {ck:?} reachable more than once or cyclic"
                );
                let c = &self.containers[ck];
                let mut seen_children: BTreeSet<TilingChild> = BTreeSet::new();
                for &child in &c.children {
                    assert!(
                        seen_children.insert(child),
                        "I1 violation: duplicate child {child:?} inside container {ck:?}"
                    );
                    match child {
                        TilingChild::Window(wk) => {
                            assert!(
                                self.windows.contains_key(wk),
                                "I1 violation: dangling WindowKey {wk:?} in container {ck:?}"
                            );
                            assert_eq!(
                                self.windows[wk].placement,
                                WindowPlacement::Tiling { parent: ck },
                                "I1 violation: window {wk:?} placement does not match parent {ck:?}"
                            );
                        }
                        TilingChild::Container(sub_ck) => {
                            assert!(
                                self.containers.contains_key(sub_ck),
                                "I1 violation: dangling ContainerKey {sub_ck:?} in container {ck:?}"
                            );
                            assert_eq!(
                                self.containers[sub_ck].parent,
                                ContainerParent::Container(ck),
                                "I1 violation: container {sub_ck:?} parent does not match {ck:?}"
                            );
                            stack.push(sub_ck);
                        }
                    }
                }
            }
        }

        assert_eq!(
            visited_containers.len(),
            self.containers.len(),
            "I2 violation: leaked container arena slots ({} reachable vs {} total)",
            visited_containers.len(),
            self.containers.len()
        );
    }

    fn assert_i3_window_partition_and_bijections(&self) {
        let mut placements_seen: BTreeMap<WindowKey, usize> = BTreeMap::new();

        for (ck, c) in &self.containers {
            for &ch in &c.children {
                if let TilingChild::Window(wk) = ch {
                    *placements_seen.entry(wk).or_insert(0) += 1;
                    assert_eq!(
                        self.windows[wk].placement,
                        WindowPlacement::Tiling { parent: ck },
                        "I3 violation: tiling window {wk:?} placement mismatch"
                    );
                }
            }
        }
        for (ws_key, ws) in &self.workspaces {
            for &wk in &ws.floating_windows {
                *placements_seen.entry(wk).or_insert(0) += 1;
                assert_eq!(
                    self.windows[wk].placement,
                    WindowPlacement::Floating { workspace: ws_key },
                    "I3 violation: floating window {wk:?} placement mismatch"
                );
            }
            for &wk in &ws.native_fullscreen_windows {
                *placements_seen.entry(wk).or_insert(0) += 1;
                assert!(
                    matches!(
                        self.windows[wk].placement,
                        WindowPlacement::NativeFullscreen { workspace, .. } if workspace == ws_key
                    ),
                    "I3 violation: native fullscreen window {wk:?} placement mismatch"
                );
            }
            for &wk in &ws.native_hidden_app_windows {
                *placements_seen.entry(wk).or_insert(0) += 1;
                assert!(
                    matches!(
                        self.windows[wk].placement,
                        WindowPlacement::NativeHiddenApp { workspace, .. } if workspace == ws_key
                    ),
                    "I3 violation: native hidden-app window {wk:?} placement mismatch"
                );
            }
        }
        for &wk in &self.minimized_windows {
            *placements_seen.entry(wk).or_insert(0) += 1;
            assert!(
                matches!(
                    self.windows[wk].placement,
                    WindowPlacement::NativeMinimized { .. }
                ),
                "I3 violation: minimized window {wk:?} placement mismatch"
            );
        }
        for &wk in &self.popup_windows {
            *placements_seen.entry(wk).or_insert(0) += 1;
            assert_eq!(
                self.windows[wk].placement,
                WindowPlacement::Popup,
                "I3 violation: popup window {wk:?} placement mismatch"
            );
        }

        assert_eq!(
            placements_seen.len(),
            self.windows.len(),
            "I3 violation: placement lists do not cover exact window arena"
        );
        for (wk, count) in placements_seen {
            assert_eq!(
                count, 1,
                "I3 violation: window {wk:?} appears in {count} placement lists"
            );
        }

        self.assert_i3_window_bijections();
    }

    fn assert_i3_window_bijections(&self) {
        // `window_by_id` total bijection
        assert_eq!(
            self.window_by_id.len(),
            self.windows.len(),
            "I3 violation: window_by_id size mismatch"
        );
        for (wk, w) in &self.windows {
            assert_eq!(
                self.window_by_id.get(&w.id),
                Some(&wk),
                "I3 violation: window_by_id bijection broken for {:?}",
                w.id
            );
        }

        // `window_by_handle` exact bijection over `Some(handle)` windows
        let expected_handles = self
            .windows
            .values()
            .filter(|w| w.platform_handle.is_some())
            .count();
        assert_eq!(
            self.window_by_handle.len(),
            expected_handles,
            "I3 violation: window_by_handle cardinality mismatch"
        );
        for (wk, w) in &self.windows {
            if let Some(h) = w.platform_handle {
                assert_eq!(
                    self.window_by_handle.get(&h),
                    Some(&wk),
                    "I3 violation: window_by_handle bijection broken for {h:?}"
                );
            }
        }
    }

    fn assert_i4_mru_permutations(&self) {
        for (ck, c) in &self.containers {
            assert_eq!(
                c.mru_order.len(),
                c.children.len(),
                "I4 violation: container {ck:?} mru_order length mismatch"
            );
            let mru_set: BTreeSet<TilingChild> = c.mru_order.iter().copied().collect();
            let child_set: BTreeSet<TilingChild> = c.children.iter().copied().collect();
            assert_eq!(
                mru_set, child_set,
                "I4 violation: container {ck:?} mru_order is not a duplicate-free permutation of children"
            );
        }

        for (ws_key, ws) in &self.workspaces {
            let mut expected: BTreeSet<WindowKey> = BTreeSet::new();
            for (wk, _) in &self.windows {
                if self.window_workspace(wk) == Some(ws_key) {
                    expected.insert(wk);
                }
            }
            assert_eq!(
                ws.mru_windows.len(),
                expected.len(),
                "I4 violation: workspace {ws_key:?} mru_windows length mismatch"
            );
            let actual: BTreeSet<WindowKey> = ws.mru_windows.iter().copied().collect();
            assert_eq!(
                actual, expected,
                "I4 violation: workspace {ws_key:?} mru_windows is not a duplicate-free permutation"
            );
        }
    }

    fn assert_i5_i10_monitor_workspace_partition(&self) {
        assert!(
            !self.monitors.is_empty(),
            "I5 violation: zero monitors exist"
        );
        assert_eq!(
            self.monitor_order.len(),
            self.monitors.len(),
            "I5 violation: monitor_order length does not match monitors arena"
        );
        let order_set: BTreeSet<MonitorKey> = self.monitor_order.iter().copied().collect();
        let arena_set: BTreeSet<MonitorKey> = self.monitors.keys().collect();
        assert_eq!(
            order_set, arena_set,
            "I5 violation: monitor_order has duplicates or mismatched keys"
        );
        if let Some(prev_ws) = self.prev_focused_workspace {
            assert!(
                self.workspaces.contains_key(prev_ws),
                "I5 violation: prev_focused_workspace {prev_ws:?} missing from workspaces arena"
            );
        }
        let mut seen_ws: BTreeSet<WorkspaceKey> = BTreeSet::new();
        for (mk, mon) in &self.monitors {
            assert!(
                !mon.workspaces.is_empty(),
                "I10 violation: monitor {mk:?} has empty workspace list"
            );
            assert!(
                mon.workspaces.contains(&mon.visible_workspace),
                "I5 violation: monitor {mk:?} visible_workspace not in monitor.workspaces"
            );
            if let Some(prev_vis) = mon.prev_visible_workspace {
                assert!(
                    mon.workspaces.contains(&prev_vis),
                    "I5 violation: monitor {mk:?} prev_visible_workspace {prev_vis:?} not on monitor"
                );
            }
            assert_eq!(
                mon.workspace_mru.len(),
                mon.workspaces.len(),
                "I5 violation: monitor {mk:?} workspace_mru length mismatch"
            );
            let mru_set: BTreeSet<WorkspaceKey> = mon.workspace_mru.iter().copied().collect();
            let ws_set: BTreeSet<WorkspaceKey> = mon.workspaces.iter().copied().collect();
            assert_eq!(
                mru_set, ws_set,
                "I5 violation: monitor {mk:?} workspace_mru is not a duplicate-free permutation"
            );
            for &wk in &mon.workspaces {
                assert!(
                    seen_ws.insert(wk),
                    "I10 violation: workspace {wk:?} assigned to multiple monitors"
                );
                assert!(
                    self.workspaces.contains_key(wk),
                    "I5 violation: monitor {mk:?} references missing workspace {wk:?}"
                );
                assert_eq!(
                    self.workspaces[wk].monitor, mk,
                    "I5 violation: workspace {wk:?} monitor backpointer mismatch"
                );
            }
        }
        assert_eq!(
            seen_ws.len(),
            self.workspaces.len(),
            "I10 violation: monitor workspace lists do not cover all workspaces"
        );

        assert_eq!(
            self.workspace_by_name.len(),
            self.workspaces.len(),
            "I5 violation: workspace_by_name cardinality mismatch"
        );
        for (wk, ws) in &self.workspaces {
            assert_eq!(
                self.workspace_by_name.get(&ws.name),
                Some(&wk),
                "I5 violation: workspace_by_name bijection broken for {}",
                ws.name
            );
        }
    }

    fn assert_i6_weight_positivity(&self) {
        for (ck, c) in &self.containers {
            assert!(
                c.weight.is_finite() && c.weight >= MIN_WEIGHT,
                "I6 violation: container {ck:?} has invalid weight {}",
                c.weight
            );
        }
        for (wk, w) in &self.windows {
            assert!(
                w.weight.is_finite() && w.weight >= MIN_WEIGHT,
                "I6 violation: window {wk:?} has invalid weight {}",
                w.weight
            );
        }
    }

    fn assert_i7_post_normalization_tightness(&self) {
        for (ws_key, ws) in &self.workspaces {
            let root = ws.root_tiling;
            let root_node = &self.containers[root];
            assert_eq!(
                root_node.life_status,
                ContainerLifeStatus::Alive,
                "I7 violation: workspace {ws_key:?} root container is not Alive"
            );
            if self.settings.flatten_containers {
                assert!(
                    !(root_node.children.len() == 1
                        && matches!(root_node.children[0], TilingChild::Container(_))),
                    "I7 violation: root container {root:?} has sole child Container while flatten_containers=true"
                );
            }
        }

        for (ck, c) in &self.containers {
            let ContainerParent::Container(parent) = c.parent else {
                continue;
            };
            assert!(
                !c.children.is_empty(),
                "I7 violation: empty non-root container {ck:?} survived normalization"
            );
            if self.settings.flatten_containers {
                assert_ne!(
                    c.children.len(),
                    1,
                    "I7 violation: single-child non-root container {ck:?} survived normalization"
                );
            }
            let inhabited_cnt = c
                .children
                .iter()
                .filter(|&&ch| self.is_child_structurally_inhabited(ch))
                .count();
            let expected_status = match inhabited_cnt {
                0 => ContainerLifeStatus::DeadOrInvisible,
                1 if self.settings.flatten_containers => ContainerLifeStatus::MustBeFlattened,
                _ => ContainerLifeStatus::Alive,
            };
            assert_eq!(
                c.life_status, expected_status,
                "I7 violation: container {ck:?} life_status {:?} != expected {expected_status:?}",
                c.life_status
            );

            if self.settings.opposite_orientation {
                let p_orient = self.containers[parent].orientation;
                match c.life_status {
                    ContainerLifeStatus::Alive => {
                        if c.layout != LayoutKind::Accordion {
                            let alive_ancestor =
                                self.resolve_alive_container(parent).unwrap_or(parent);
                            assert_eq!(
                                c.orientation,
                                self.containers[alive_ancestor].orientation.opposite(),
                                "I7 violation: Alive nested container {ck:?} orientation did not flip opposite ancestor"
                            );
                        }
                    }
                    ContainerLifeStatus::MustBeFlattened => {
                        assert_eq!(
                            c.orientation, p_orient,
                            "I7 violation: MustBeFlattened container {ck:?} must match parent orientation"
                        );
                    }
                    ContainerLifeStatus::DeadOrInvisible => {}
                }
            }
        }
    }

    fn assert_i8_focus_validity(&self) {
        let ws = self.global_focus.workspace;
        assert!(
            self.workspaces.contains_key(ws),
            "I8 violation: global_focus.workspace {ws:?} missing"
        );
        assert!(
            self.is_workspace_visible(ws),
            "I8 violation: global_focus.workspace {ws:?} is not its monitor's visible_workspace"
        );
        if let Some(wk) = self.global_focus.window {
            assert!(
                self.windows.contains_key(wk),
                "I8 violation: global_focus.window {wk:?} missing"
            );
            assert!(
                !matches!(
                    self.windows[wk].placement,
                    WindowPlacement::NativeMinimized { .. } | WindowPlacement::Popup
                ),
                "I8 violation: global_focus.window {wk:?} has workspace-less placement"
            );
            assert_eq!(
                self.window_workspace(wk),
                Some(ws),
                "I8 violation: global_focus.window {wk:?} does not belong to global_focus.workspace {ws:?}"
            );
            assert!(
                !self.windows[wk].is_pending_close(),
                "I8 violation: global_focus.window {wk:?} is PendingClose"
            );
            assert!(
                self.lock_frozen || self.windows[wk].life_status != WindowLifeStatus::Dead,
                "I8 violation: global_focus.window {wk:?} is Dead outside lock_frozen"
            );
        }
    }

    fn assert_i9_fullscreen_uniqueness(&self) {
        for mon in self.monitors.values() {
            let ws_key = mon.visible_workspace;
            let ws = &self.workspaces[ws_key];

            // Floating windows on visible workspaces must not retain `is_fullscreen == true` post-layout.
            for &fw in &ws.floating_windows {
                let w = &self.windows[fw];
                if w.is_focusable_inhabited() {
                    assert!(
                        !w.is_fullscreen,
                        "I9 violation: floating window {fw:?} on visible workspace retained is_fullscreen"
                    );
                }
            }

            let mru_tiling = self.most_recent_inhabited_tiling_window(ws.root_tiling);
            let mut fullscreen_tiling = Vec::new();
            let mut stack = vec![ws.root_tiling];
            while let Some(ck) = stack.pop() {
                for &ch in &self.containers[ck].children {
                    match ch {
                        TilingChild::Window(wk) => {
                            let w = &self.windows[wk];
                            if w.is_focusable_inhabited()
                                && !w.is_user_manipulating
                                && w.is_fullscreen
                            {
                                fullscreen_tiling.push(wk);
                            }
                        }
                        TilingChild::Container(sub) => stack.push(sub),
                    }
                }
            }
            assert!(
                fullscreen_tiling.len() <= 1,
                "I9 violation: multiple fullscreen tiling windows on visible workspace {ws_key:?}: {fullscreen_tiling:?}"
            );
            if let Some(&fs_win) = fullscreen_tiling.first() {
                assert_eq!(
                    Some(fs_win),
                    mru_tiling,
                    "I9 violation: fullscreen tiling window {fs_win:?} != root_tiling MRU {mru_tiling:?}"
                );
            }
        }
    }
}

struct CachedRestorePlan {
    win: WindowNode,
    ws_name: Option<LogicalWorkspaceName>,
    monitor_id: Option<String>,
    root_layout: Option<LayoutKind>,
    root_orient: Option<Orientation>,
    sibling_handles: Vec<PlatformWindowHandle>,
}

/// Proportionally translates & DPI-scales a floating window rect when moving across monitors
/// (TDD.md §3.3 #1, upstream `layoutRecursive.swift:81-99`).
pub(crate) fn transfer_floating_rect(
    rect: Rect,
    src_monitor: &MonitorInfo,
    dst_monitor: &MonitorInfo,
) -> Rect {
    let scale_ratio = (dst_monitor.unit_scale() / src_monitor.unit_scale()).clamp(0.1, 10.0);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "scaled dimensions are clamped to destination work_area bounds"
    )]
    let scaled_w = (f64::from(rect.width.max(1)) * scale_ratio)
        .round()
        .clamp(1.0, f64::from(dst_monitor.work_area.width.max(1))) as i32;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "scaled dimensions are clamped to destination work_area bounds"
    )]
    let scaled_h = (f64::from(rect.height.max(1)) * scale_ratio)
        .round()
        .clamp(1.0, f64::from(dst_monitor.work_area.height.max(1))) as i32;

    let src_wa = src_monitor.work_area;
    let dst_wa = dst_monitor.work_area;
    let rel_x = if src_wa.width > 0 {
        (f64::from(rect.center().x) - f64::from(src_wa.x)) / f64::from(src_wa.width)
    } else {
        0.5
    }
    .clamp(0.0, 1.0);
    let rel_y = if src_wa.height > 0 {
        (f64::from(rect.center().y) - f64::from(src_wa.y)) / f64::from(src_wa.height)
    } else {
        0.5
    }
    .clamp(0.0, 1.0);

    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped within destination i32 work_area"
    )]
    let center_x = dst_wa
        .x
        .saturating_add((rel_x * f64::from(dst_wa.width.max(0))).round() as i32);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamped within destination i32 work_area"
    )]
    let center_y = dst_wa
        .y
        .saturating_add((rel_y * f64::from(dst_wa.height.max(0))).round() as i32);

    let max_x = dst_wa.right().saturating_sub(scaled_w).max(dst_wa.x);
    let max_y = dst_wa.bottom().saturating_sub(scaled_h).max(dst_wa.y);
    let x = center_x.saturating_sub(scaled_w / 2).clamp(dst_wa.x, max_x);
    let y = center_y.saturating_sub(scaled_h / 2).clamp(dst_wa.y, max_y);
    Rect::new(x, y, scaled_w, scaled_h)
}

pub(crate) fn usize_to_f64(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}

pub(crate) fn sanitize_weight(weight: f64) -> f64 {
    if weight.is_finite() {
        weight.max(MIN_WEIGHT)
    } else {
        1.0
    }
}

fn ws_key_mark_dirty(world: &mut WorldState, ws: WorkspaceKey) {
    if let Some(node) = world.workspaces.get_mut(ws) {
        node.layout_dirty = true;
    }
}

pub(crate) fn apply_mru_insert<T: Copy + PartialEq>(
    mru: &mut SmallVec<[T; 8]>,
    item: T,
    policy: MruPolicy,
) {
    match policy {
        MruPolicy::PromoteToFront => {
            mru.retain(|x| *x != item);
            mru.insert(0, item);
        }
        MruPolicy::PreservePosition => {
            if !mru.contains(&item) {
                mru.push(item);
            }
        }
        MruPolicy::InsertAtBack => {
            mru.retain(|x| *x != item);
            mru.push(item);
        }
    }
}

fn apply_mru_insert_vec<T: Copy + PartialEq>(mru: &mut Vec<T>, item: T, policy: MruPolicy) {
    match policy {
        MruPolicy::PromoteToFront => {
            mru.retain(|x| *x != item);
            mru.insert(0, item);
        }
        MruPolicy::PreservePosition => {
            if !mru.contains(&item) {
                mru.push(item);
            }
        }
        MruPolicy::InsertAtBack => {
            mru.retain(|x| *x != item);
            mru.push(item);
        }
    }
}

fn synthetic_fallback_monitor_info() -> MonitorInfo {
    MonitorInfo {
        id: "__virtual_fallback__".to_owned(),
        name: "Virtual Fallback Display".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 0, 1920, 1080),
        coord_space: CoordSpace::Logical,
        scale_factor: 1.0,
        appkit_screen_index: None,
        tiling_height_inset: 0,
    }
}

fn default_workspace_name(n: usize) -> LogicalWorkspaceName {
    default_workspace_name_u64(n as u64)
}

fn default_workspace_name_u64(n: u64) -> LogicalWorkspaceName {
    LogicalWorkspaceName::parse(n.to_string()).unwrap_or_else(|_| {
        // Positive ASCII decimal digits are always valid non-reserved workspace names.
        unreachable!("numeric workspace name must always parse")
    })
}
