//! `PlatformBackend` trait, non-blocking layout plan ops, platform events, and L1/L4 mock backend
//! (TDD.md §6.1–§6.3, §10.2).

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::{
    BackendCapabilities, CompiledKeymap, MonitorInfo, PlatformError, PlatformWindowHandle, Point,
    Rect, SimInstant, Size,
};

/// Correlation token tying an off-Brain async platform RPC back to its suspended `ShellTransaction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CommandToken(pub u64);

/// Strategy used by a platform backend to hide windows belonging to inactive workspaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HideMethod {
    /// macOS offscreen corner parking (leaves 1px corner anchor).
    CornerPark,
    /// Intent only. Never grants authority to unminimize.
    MacMinimizePending,
    /// Verified manager minimization, consumed before restoring.
    MacMinimized,
    /// Linux X11 `UnmapWindow` + `IconicState` + `_NET_WM_STATE_HIDDEN`.
    X11Unmap,
    /// Lifetime-specific X11 hide, persisted before touching the client.
    X11UnmapMarked([u32; 4]),
    /// Linux Wayland compositor minimize (`skipNextEffect` / `skipTaskbar`).
    WaylandMinimize,
    /// Windows `IApplicationView::SetCloak` + `ITaskbarList2::DeleteTab`.
    Win32Cloak,
}

/// Phase 1–2 layout operation (unhide if needed, then move/resize to `target_rect`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct WindowShowMoveOp {
    pub handle: PlatformWindowHandle,
    pub tx_gen: u64,
    pub topology_epoch: u64,
    pub unhide: bool,
    pub target_rect: Rect,
    /// Current floating vs. tiling placement so OS backends enforce or honor client
    /// `ConfigureRequest`s dynamically across `layout floating` / `layout tiling` transitions.
    #[serde(default)]
    pub is_floating: bool,
    /// True when the window is currently in `WindowPlacement::NativeFullscreen` so Wayland/X11
    /// backends unhide/raise it without calling `move_resize_frame` / `frameGeometry = ...`.
    #[serde(default)]
    pub is_native_fullscreen: bool,
    /// Set when the window crosses monitors with differing scale factors (raises settle window).
    pub cross_dpi_move: bool,
}

/// Temporary frame and journaled process identity for macOS resize-before-park.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResizePark {
    pub size: Size,
    pub pid: u32,
    pub process_start_time: u64,
    /// Only a previously confirmed park may be re-anchored after a display change.
    pub previous: Option<Rect>,
}

/// Identity of one ordinary macOS corner move across superseding plans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CornerAttempt {
    pub pid: u32,
    pub process_start_time: u64,
    pub lifetime: OneShotPermit,
    pub write: OneShotPermit,
}

/// Phase 3 workspace-hiding operation (dispatched ONLY after WAL confirms `wal_seq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowHideOp {
    pub handle: PlatformWindowHandle,
    pub tx_gen: u64,
    pub topology_epoch: u64,
    pub method: HideMethod,
    /// Target corner anchor when `method == HideMethod::CornerPark`.
    pub park_position: Option<Point>,
    #[serde(skip)]
    pub corner_attempt: Option<CornerAttempt>,
    /// Temporary size for a verified macOS built-in park. Never used for restoration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize_park: Option<ResizePark>,
    /// Safe visible rect persisted to WAL for crash-recovery restoration.
    pub restore_rect: Rect,
}

/// Phase 4 OS focus operation carrying unified monotonic `focus_gen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusOp {
    pub target: Option<PlatformWindowHandle>,
    pub focus_gen: u64,
    pub raise: bool,
}

/// Volume control request (`volume up/down/set/mute/unmute/mute-toggle`, TDD.md §6.1, §7.3.4).
///
/// `Up` and `Down` carry `step_bps` (basis points of `0..=10_000`, default `625` = `6.25%` =
/// macOS 1/16th notch, preventing Bluetooth AVRCP quantization stalls).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeOp {
    Up { step_bps: u16, show_gui: bool },
    Down { step_bps: u16, show_gui: bool },
    Set { percent: u8, show_gui: bool },
    Mute { show_gui: bool },
    Unmute { show_gui: bool },
    MuteToggle { show_gui: bool },
}

impl VolumeOp {
    /// Standard macOS 1/16th notch (`6.25%` = `625` basis points), matching upstream `VolumeCommand.swift`.
    pub const STANDARD_STEP_BPS: u16 = 625;

    #[must_use]
    pub const fn show_gui(self) -> bool {
        match self {
            Self::Up { show_gui, .. }
            | Self::Down { show_gui, .. }
            | Self::Set { show_gui, .. }
            | Self::Mute { show_gui }
            | Self::Unmute { show_gui }
            | Self::MuteToggle { show_gui } => show_gui,
        }
    }
}

/// Native OS window-state mutation request (`macos-native-fullscreen` / `macos-native-minimize`,
/// `TDD.md §6.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NativeWindowStateOp {
    /// Set or toggle OS-native fullscreen (`Some(true)` = on, `Some(false)` = off, `None` = toggle).
    SetFullscreen(Option<bool>),
    /// Minimize the target window natively via the OS API.
    Minimize,
}

/// Dynamic runtime settings propagated from `DaemonBrain` to `PlatformBackend` across startup,
/// `reload-config`, and `enable on|off` (`TDD.md §6.1, §7.3, §8.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct RuntimeBackendConfig {
    /// Effective macOS auto-unhide toggle (`enabled && !read_only && config.automatically_unhide_macos_hidden_apps`).
    pub automatically_unhide_macos_hidden_apps: bool,
    /// Effective global `MouseMoved` / FFM monitor toggle (`enabled && !read_only && config.focus_follows_mouse.enabled`).
    pub focus_follows_mouse: bool,
    /// Effective Linux `[os.linux.key-mapping].use-physical-preset` setting (intentionally NOT gated
    /// by `enabled` so config reloads while disabled preserve the setting for `enable on`, `H4`).
    #[serde(default)]
    pub use_physical_preset: bool,
    /// True iff the WM is actively managing windows (`enabled && !read_only_daemon`), gating
    /// interactive X11 `_NET_WM_MOVERESIZE` drags and direct unminimize fallback (`H1`, `H2`).
    #[serde(default)]
    pub wm_active: bool,
    /// Effective Linux KDE `[os.linux.kde].modal-overlay` opt-in toggle (`TDD.md §6.1, §8.3`).
    #[serde(default)]
    pub kde_modal_overlay: bool,
}

/// Authoritative EWMH workspace/desktop snapshot pushed off-Brain for X11 pagers & bars
/// (`TDD.md §6.1, §8.2`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkspaceDesktopSnapshot {
    /// Canonically sorted workspace names (`_NET_NUMBER_OF_DESKTOPS` & `_NET_DESKTOP_NAMES`).
    pub workspace_names: Vec<String>,
    /// 0-based index of the globally focused workspace in `workspace_names` (`_NET_CURRENT_DESKTOP`).
    pub current_desktop: u32,
    /// Canonically sorted `(handle, desktop_index)` pairs for managed windows on a workspace (`_NET_WM_DESKTOP`).
    pub window_desktops: Vec<(PlatformWindowHandle, u32)>,
    /// Authoritative single-monitor usable workarea (`_NET_WORKAREA` repeated `N` times); `None`
    /// on multi-monitor setups so X11 deletes `_NET_WORKAREA` (i3 parity, `H1`).
    pub workarea: Option<Rect>,
}

/// OS hit-test attribution accompanying [`PlatformEvent::PointerMoved`] (`TDD.md §6.3, §7.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PointerHit {
    /// OS hit-test resolved a top-level window handle under the cursor (may be managed or unmanaged).
    OsWindow(PlatformWindowHandle),
    /// OS hit-test explicitly landed on non-window UI (menu bar dropdown, Dock, Control Center, desktop).
    NonWindowUi,
    /// Backend did not perform OS hit-testing; Brain falls back to `WorldState` geometry hit-testing.
    #[default]
    Unknown,
}

/// Process identity for lazy icon lookup. Group windows by app, never by title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayApp {
    pub id: String,
    pub name: String,
    pub pid: u32,
    pub count: usize,
    /// Lifetime of the representative live window, never the reusable native handle.
    pub token: u64,
    pub floating: bool,
    pub workspace: Option<String>,
}

/// A separate local editor gesture, never a serialized command or app identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayRuleEdit {
    pub request_id: u64,
    pub token: u64,
    pub origin: String,
    /// Echo the generation that rendered this gesture, not the latest tray snapshot.
    pub rule_generation: u64,
    pub revision: [u8; 32],
    pub floating: bool,
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayRuleStatus {
    Saving,
    /// Admission released, but the writer may still return a receipt.
    TimedOut,
    Saved,
    Unconfirmed,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayRuleFeedback {
    pub request_id: u64,
    pub token: u64,
    pub status: TrayRuleStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Independent source, tab, editor and session flags"
)]
pub struct MacTrayDetails {
    /// Opaque identity of the accepted configuration, even across byte-identical reloads.
    pub rule_generation: u64,
    pub rule_revision: Option<[u8; 32]>,
    pub rule_feedback: Option<TrayRuleFeedback>,
    /// Representative tokens whose launch choices differ across synthesized profiles.
    pub platform_specific_rules: std::collections::BTreeSet<u64>,
    pub settings_open: bool,
    pub locked: bool,
    pub by_workspace: std::collections::BTreeMap<String, Vec<TrayApp>>,
    pub config_path: Option<std::path::PathBuf>,
    pub explicit: bool,
    pub native_tabs: bool,
}

/// Coalesced tray/menubar UI snapshot pushed off-Brain from `DaemonBrain` (`TDD.md §6.1, §7.3.4`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrayMenuState {
    /// Local only. Never send config paths or process metadata over bridge IPC.
    #[serde(skip)]
    pub mac: MacTrayDetails,
    pub active_workspace: String,
    pub active_mode: Option<String>,
    pub enabled: bool,
    pub read_only: bool,
    pub workspaces: Vec<String>,
    /// GNOME only. One live window count per workspace, in the same order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_window_counts: Vec<usize>,
    /// Shell resolves its own window handles to app icons locally.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_window_ids: Vec<Vec<u64>>,
    /// Parallel to the GNOME handle list. Zero means there is no stable application ID.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_window_tokens: Vec<Vec<u64>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub workspace_labels: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub config_editor: bool,
    /// (monitor ID, visible workspace name) in the same spatial order as list-monitors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_workspaces: Vec<(String, String)>,
    pub focused_monitor_id: Option<String>,
    pub wal_warning: Option<String>,
    pub login_item_warning: Option<String>,
}

/// Maximum Unicode scalar characters for tray/menubar warning items so long OS errors
/// never stretch native popup menus across the screen.
pub const TRAY_WARNING_MAX_CHARS: usize = 56;

/// Normalizes whitespace/control runs to single spaces and truncates `text` to at most
/// `max_chars` Unicode scalar values (appending `"…"` when truncated).
///
/// Always call this **before** platform mnemonic escaping (`_` -> `__`, `&` -> `&&`)
/// so truncation can never split an escaped pair.
#[must_use]
pub fn truncate_tray_label(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut normalized = String::with_capacity(text.len());
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            normalized.push(ch);
            prev_space = false;
        }
    }
    if normalized.ends_with(' ') {
        normalized.pop();
    }
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = normalized.chars().take(max_chars - 1).collect();
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    out.push('…');
    out
}

impl TrayMenuState {
    /// Display only. Always use the canonical name for action dispatch.
    #[must_use]
    pub fn workspace_label(&self, name: &str) -> String {
        self.workspace_labels
            .get(name)
            .filter(|s| !s.is_empty())
            .map_or_else(|| name.to_owned(), |label| format!("[{name}] {label}"))
    }
}

/// Non-blocking user actions emitted by the OS tray/menubar into `DaemonBrain` (`TDD.md §6.2, §7.3.4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrayAction {
    /// Emergency mode escape hatch (`"Exit '<mode>' -> main"`).
    ExitModeToMain,
    /// Toggle `enable on` / `enable off`.
    ToggleEnable,
    /// Trigger asynchronous `reload-config`.
    ReloadConfig,
    /// Local desktop actions, never accepted via serialized bridge commands.
    #[serde(skip)]
    EditConfig,
    /// Open Settings directly to the App rules page.
    #[serde(skip)]
    OpenAppRules,
    /// Open an editor only. The daemon resolves this token against live windows.
    #[serde(skip)]
    AppSettings(u64),
    /// Explicit native macOS inline editor interaction. Never accept via IPC.
    #[serde(skip)]
    EditAppRule(TrayRuleEdit),
    /// Switch to the selected workspace name.
    SwitchWorkspace(String),
    /// Trigger Brain-owned non-blocking recovery/unhide (`enable off` / refresh).
    RecoverWindows,
    /// Request clean shutdown followed by user-confirmed allowlisted `/usr/bin/tccutil reset Accessibility`.
    ResetAccessibilityTcc,
    /// Request graceful daemon shutdown.
    Quit,
}

/// Crash-recovery entry persisted in the 2-phase atomic WAL (TDD.md §10.2).
///
/// Intentionally stores ZERO window titles or private content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryEntry {
    pub handle: PlatformWindowHandle,
    pub pid: u32,
    pub process_start_time: u64,
    pub restore_rect: Rect,
    pub parked_corner_pos: Option<Point>,
    pub hide_method: HideMethod,
    pub taskbar_removed: bool,
    /// Exact temporary size committed before a fitted macOS park.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_size: Option<Size>,
}

/// Result returned by bounded synchronous clean-shutdown restoration (TDD.md §10.2 Layer 3).
///
/// The clean-exit watchdog sentinel is emitted ONLY when `failed == 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RestoreSummary {
    pub restored: usize,
    pub failed: usize,
}

impl RestoreSummary {
    pub const fn all_restored(self) -> bool {
        self.failed == 0
    }
}

/// Pure, immutable layout diff emitted by `aero-core` and staged off-Brain by `PlanCoordinator`
/// (TDD.md §6.1–§6.2).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DesiredLayoutPlan {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub x11_show_lifetimes: Vec<(PlatformWindowHandle, [u32; 4])>,
    pub plan_id: u64,
    pub wal_seq: u64,
    pub topology_epoch: u64,
    pub show_and_move: Vec<WindowShowMoveOp>,
    pub hides: Vec<WindowHideOp>,
    pub recovery_entries: Vec<RecoveryEntry>,
    pub focus: Option<FocusOp>,
    pub warp_pointer: Option<Point>,
    pub suppress_focus_from_hiding: SmallVec<[PlatformWindowHandle; 8]>,
}

impl DesiredLayoutPlan {
    pub fn focus_lifetime(&self) -> Option<[u32; 4]> {
        let handle = self.focus?.target?;
        self.x11_show_lifetimes
            .iter()
            .find(|(h, _)| *h == handle)
            .map(|(_, t)| *t)
    }

    pub fn is_empty(&self) -> bool {
        self.show_and_move.is_empty()
            && self.hides.is_empty()
            && self.focus.is_none()
            && self.warp_pointer.is_none()
    }
}

/// Only a missed acknowledgement deadline can grant the X11 timeout allowance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WalFailure {
    #[default]
    Write,
    Worker,
    Deadline,
}

/// Per-window or per-stage completion outcome emitted by OS workers back to the Brain (TDD.md §6.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApplyOutcome {
    Applied {
        handle: PlatformWindowHandle,
        tx_gen: u64,
        observed_rect: Rect,
    },
    Clamped {
        handle: PlatformWindowHandle,
        tx_gen: u64,
        observed_rect: Rect,
        min_size: Size,
    },
    /// AX accepted the move but readback did not prove the park. Retain the WAL.
    ParkUnconfirmed {
        handle: PlatformWindowHandle,
        tx_gen: u64,
    },
    /// Position verified, but the parked frame is smaller than the restore frame.
    ParkSizeChanged {
        handle: PlatformWindowHandle,
        tx_gen: u64,
        observed_rect: Rect,
    },
    Hidden {
        handle: PlatformWindowHandle,
        tx_gen: u64,
    },
    FocusApplied {
        focus_gen: u64,
        target: Option<PlatformWindowHandle>,
    },
    DroppedStaleEpoch {
        handle: PlatformWindowHandle,
        tx_gen: u64,
    },
    HandleRemapped {
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    },
    WindowGone {
        handle: PlatformWindowHandle,
        tx_gen: u64,
    },
    AccessDenied {
        handle: PlatformWindowHandle,
        tx_gen: u64,
    },
    /// No hide was admitted. The WAL may already have been published.
    GnomeHideRejected {
        plan_id: u64,
        epoch: u64,
        cancelled_at_show: bool,
    },
    WalFailed {
        #[serde(default)]
        kind: WalFailure,
        plan_id: u64,
        wal_seq: u64,
        reason: String,
    },
}

/// Async off-Brain RPC payloads returned in `PlatformEvent::RpcResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RpcPayload {
    BindingsApplied {
        mode: String,
        warnings: Vec<String>,
    },
    CloseDispatched {
        closed: bool,
    },
    WindowTitles(Vec<(PlatformWindowHandle, Option<String>)>),
    WindowDebugInfo(String),
    PointerPosition(Point),
    VolumeAdjusted {
        percent: Option<u8>,
        muted: Option<bool>,
    },
    LoginItemUpdated {
        enabled: bool,
    },
    NativeWindowStateApplied {
        changed: bool,
        active: bool,
    },
}

/// Snapshot metadata reported when an OS window is discovered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct WindowCreationInfo {
    pub handle: PlatformWindowHandle,
    pub pid: u32,
    pub process_start_time: u64,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub frame: Rect,
    pub is_floating_default: bool,
    /// Otherwise tileable window floated solely by a classifier preference.
    #[serde(default)]
    pub is_rule_float: bool,
    pub is_native_fullscreen: bool,
    pub is_minimized: bool,
    /// True when the owning application is natively hidden (macOS `Cmd+H`) and not auto-unhidden.
    #[serde(default)]
    pub is_app_hidden: bool,
    /// True when the window is running under `XWayland` inside a Wayland compositor (widens
    /// logical-coord geometry tolerance by `+ceil(max_monitor_scale)`, `TDD.md §6.3 B`).
    #[serde(default)]
    pub is_xwayland: bool,
}

/// An in-process event can be consumed once. Supersession invalidates queued copies.
#[derive(Clone, Debug, Default)]
pub struct OneShotPermit(Arc<std::sync::atomic::AtomicBool>);

pub type RepeatPermit = OneShotPermit;

impl PartialEq for OneShotPermit {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for OneShotPermit {}

impl OneShotPermit {
    pub fn cancel(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    #[must_use]
    pub fn claim(&self) -> bool {
        !self.0.swap(true, std::sync::atomic::Ordering::AcqRel)
    }
}

/// Authenticated GNOME stream identity and positive workspace-hide evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GnomeSnapshot {
    pub epoch: u64,
    pub owned: std::collections::BTreeSet<PlatformWindowHandle>,
    pub ambiguous: std::collections::BTreeSet<PlatformWindowHandle>,
}

/// Normalized platform events fed into the Brain actor's Causal & Coalesced queues (TDD.md §6.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PlatformEvent {
    /// Verified X11 ownership transfer. The XID stays managed, but no work
    /// stamped before this minimize may mutate it or restore it on replay.
    X11Minimized {
        handle: PlatformWindowHandle,
        previous: [u32; 4],
        lifetime: [u32; 4],
        at: SimInstant,
    },
    X11WindowDestroyed {
        handle: PlatformWindowHandle,
        lifetime: [u32; 4],
        at: SimInstant,
    },
    MacWindowCreated {
        info: Box<WindowCreationInfo>,
        #[serde(skip)]
        lifetime: OneShotPermit,
        at: SimInstant,
    },
    /// Inventory/adoption events can arrive after the startup barrier.
    MacWindowDiscovered {
        info: Box<WindowCreationInfo>,
        #[serde(skip)]
        lifetime: OneShotPermit,
        at: SimInstant,
    },
    X11WindowCreated {
        info: Box<WindowCreationInfo>,
        lifetime: [u32; 4],
        at: SimInstant,
    },
    /// Native map-state reply after a checked X11 remap, not a geometry echo.
    X11Viewable {
        lifetime: Option<[u32; 4]>,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        topology_epoch: u64,
        pid: u32,
        start: u64,
    },
    ShutdownRequested,
    SessionLocked {
        at: SimInstant,
    },
    SessionUnlocked {
        at: SimInstant,
    },
    /// Native visibility and saved flags verified independently of geometry.
    KWinRestored {
        handle: PlatformWindowHandle,
        tx_gen: u64,
        hide_gen: u64,
    },
    /// Fenced native registration removal, even after a command reported `WindowGone`.
    KWinRetired {
        handle: PlatformWindowHandle,
    },
    /// Same-stream `KWin` snapshot. Unlike a handshake this preserves retry budgets.
    KWinFullRefresh {
        monitors: Vec<MonitorInfo>,
        live_windows: Vec<WindowCreationInfo>,
        minimize_ownership_known: bool,
        at: SimInstant,
    },
    /// Atomic Wayland bridge reconnect/unlock snapshot (`TDD.md §6.2, §8.3`).
    ///
    /// Emitted when a GNOME or KDE compositor bridge connects/reconnects (e.g., after GNOME
    /// screen-lock `disable()` -> `enable()` or `KWin` script reload). Carries the authoritative
    /// compositor monitor list and live managed windows so Brain diffs closed windows, inserts
    /// newly opened windows, and clears `hidden_handles`/`GeometryEchoFsm` to re-hide inactive
    /// workspaces cleanly without losing workspace assignments.
    BridgeReconnected {
        #[serde(default)]
        gnome: Option<Box<GnomeSnapshot>>,
        monitors: Vec<MonitorInfo>,
        live_windows: Vec<WindowCreationInfo>,
        /// All windows report ownership; `is_minimized` excludes bridge-owned hides.
        /// A legacy snapshot cannot establish a new native minimize for a known window.
        minimize_ownership_known: bool,
        at: SimInstant,
    },
    MonitorTopologyChanged {
        epoch: u64,
        monitors: Vec<MonitorInfo>,
    },
    WindowCreated {
        info: WindowCreationInfo,
        at: SimInstant,
    },
    WindowDiscovered {
        info: Box<WindowCreationInfo>,
        at: SimInstant,
    },
    WindowDestroyed {
        handle: PlatformWindowHandle,
        at: SimInstant,
    },
    WindowHandleRemapped {
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    },
    WindowFocused {
        handle: Option<PlatformWindowHandle>,
        explicit_user_click: bool,
        at: SimInstant,
    },
    WindowGeometryObserved {
        handle: PlatformWindowHandle,
        rect: Rect,
        left_mouse_down: bool,
        at: SimInstant,
    },
    /// Geometry with a capture generation, coalesced like ordinary geometry.
    ConfigureGeometryObserved {
        handle: PlatformWindowHandle,
        tx_gen: u64,
        rect: Rect,
        left_mouse_down: bool,
        at: SimInstant,
    },
    /// One direct frame readback after silent bridge expiry, for confirmation only.
    LateConfigureReadback {
        handle: PlatformWindowHandle,
        tx_gen: u64,
        rect: Rect,
        at: SimInstant,
    },
    WindowTitleChanged {
        handle: PlatformWindowHandle,
        title: String,
        at: SimInstant,
    },
    WindowStateChanged {
        handle: PlatformWindowHandle,
        is_native_fullscreen: Option<bool>,
        is_minimized: Option<bool>,
        is_app_hidden: Option<bool>,
        at: SimInstant,
    },
    PointerMoved {
        point: Point,
        #[serde(default)]
        hit: PointerHit,
        at: SimInstant,
    },
    LeftMouseDown {
        point: Point,
        #[serde(default)]
        alt: bool,
        at: SimInstant,
    },
    LeftMouseUp {
        point: Point,
        at: SimInstant,
    },
    /// Automatic rollback, unlike an explicit user exit, can be superseded.
    #[serde(skip)]
    GnomeBindingReplayFailed {
        permit: OneShotPermit,
        at: SimInstant,
    },
    TrayAction {
        action: TrayAction,
        at: SimInstant,
    },
    UserDragStarted {
        handle: PlatformWindowHandle,
        /// Native pre-move frame, only for an Alt-modified move (not resize).
        #[serde(default)]
        alt_move_start: Option<Rect>,
        at: SimInstant,
    },
    /// A native grab was cancelled or its input stream lost. Do not commit a drop.
    BridgeDragCancelled {
        at: SimInstant,
    },
    UserDragEnded {
        handle: PlatformWindowHandle,
        /// A confirmed native move, even if the client changed size during the grab.
        #[serde(default)]
        move_only: bool,
        final_rect: Rect,
        #[serde(default)]
        pointer: Option<Point>,
        at: SimInstant,
    },
    /// External EWMH pager/bar desktop switch request (`_NET_CURRENT_DESKTOP`, `TDD.md §6.2, §8.2`).
    ExternalDesktopSwitchRequested {
        workspace: String,
        at: SimInstant,
    },
    /// External EWMH pager/bar move-window-to-desktop request (`_NET_WM_DESKTOP`, `TDD.md §6.2, §8.2`).
    ExternalMoveWindowToDesktopRequested {
        handle: PlatformWindowHandle,
        workspace: String,
        at: SimInstant,
    },
    /// External EWMH pager/bar close-window request (`_NET_CLOSE_WINDOW`, `TDD.md §6.2, §8.2`).
    ExternalCloseWindowRequested {
        handle: PlatformWindowHandle,
        at: SimInstant,
    },
    /// External EWMH pager/bar activate/unminimize request (`_NET_ACTIVE_WINDOW` `source == 2`
    /// or `MapRequest` on a minimized window, `TDD.md §6.2, §8.2`).
    ExternalActivateWindowRequested {
        handle: PlatformWindowHandle,
        at: SimInstant,
    },
    /// Carbon ordinals are local to one registration. Only startup uses `None`.
    #[serde(skip)]
    MacHotkeyPressed {
        binding_id: u32,
        registration: Option<CommandToken>,
        mode: String,
        at: SimInstant,
    },
    /// Popup ordinals are scoped to the acknowledged `KWin` registration.
    #[serde(skip)]
    KdeModalHotkeyPressed {
        binding_id: u32,
        registration: CommandToken,
        mode: String,
        at: SimInstant,
    },
    /// In-process only. A repeat is never an IPC command or an unlock signal.
    #[serde(skip)]
    HotkeyRepeat {
        binding_id: u32,
        registration: Option<CommandToken>,
        mode: String,
        permit: RepeatPermit,
        at: SimInstant,
    },
    HotkeyTriggered {
        binding_id: u32,
        at: SimInstant,
    },
    ApplyOutcome {
        outcome: ApplyOutcome,
        at: SimInstant,
    },
    /// Raw bridge acknowledgement, never inferred from configure convergence.
    GnomeFrameApplied {
        handle: PlatformWindowHandle,
        tx_gen: u64,
        epoch: u64,
        at: SimInstant,
    },
    RpcResult {
        token: CommandToken,
        result: Result<RpcPayload, PlatformError>,
        at: SimInstant,
    },
    FullRefreshRequested {
        epoch: u64,
    },
}

/// Single external OS boundary mocked only in L1/L4 tests (`AGENTS.md §2.4`, `TDD.md §6.1`).
///
/// Every method except `restore_all_windows_blocking` is strictly non-blocking so the Brain
/// actor and `PlanCoordinator` never stall on OS IPC.
pub trait PlatformBackend: Send + Sync {
    fn capabilities(&self) -> BackendCapabilities;

    /// Backends that own window admission can exempt the live editor before
    /// intercepting its resize requests. Zero means no editor is running.
    fn set_settings_pid(&self, _pid: std::sync::Arc<std::sync::atomic::AtomicU32>) {}

    /// Optional built-in-display park. Like the ordinary planner, never performs OS RPCs.
    fn plan_resized_park(
        &self,
        _screens: &[MonitorInfo],
        _restore: Rect,
        _app_id: &str,
    ) -> Option<Rect> {
        None
    }

    /// Pure zero-RPC corner-park coordinate planner (`TDD.md §6.1, §7.3.4`).
    ///
    /// Keeps `WindowHideOp.park_position` and pre-hide WAL `RecoveryEntry.parked_corner_pos`
    /// identical on macOS (honoring adjacent-monitor/Dock avoidance and the `us.zoom.xos` 0px
    /// corner offset). Returns `None` on backends that do not corner-park.
    /// A shrunken park means AX confirmed a smaller frame at the journaled origin.
    fn plan_corner_park_position(
        &self,
        _monitor: &MonitorInfo,
        _all_monitors: &[MonitorInfo],
        _window_size: Size,
        _app_id: &str,
        _park_shrank: bool,
    ) -> Option<Point> {
        None
    }

    fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<WindowShowMoveOp>);
    /// Enqueue layout only on the authenticated stream that supplied the snapshot.
    /// Call `admit` after reserving capacity; success commits the slot.
    fn dispatch_gnome_show(
        &self,
        _epoch: u64,
        _plan_id: u64,
        _ops: Vec<WindowShowMoveOp>,
        _restore_only: bool,
        _admit: &dyn Fn() -> bool,
    ) -> bool {
        false
    }
    fn dispatch_gnome_hide(
        &self,
        _epoch: u64,
        _plan_id: u64,
        _hides: Vec<WindowHideOp>,
        _focus: Option<FocusOp>,
        _admit: &dyn Fn() -> bool,
    ) -> bool {
        false
    }
    /// Reserve on the originating ready sender before invoking `admit`.
    fn dispatch_gnome_warp(
        &self,
        _epoch: u64,
        _plan_id: u64,
        _point: Point,
        _admit: &dyn Fn() -> bool,
    ) -> bool {
        false
    }
    /// Preserve the originating X11 lifetime across asynchronous dispatch.
    fn dispatch_show_with_lifetimes(
        &self,
        plan_id: u64,
        ops: Vec<WindowShowMoveOp>,
        _lifetimes: Vec<(PlatformWindowHandle, [u32; 4])>,
    ) {
        self.dispatch_show_and_move(plan_id, ops);
    }
    fn dispatch_hide_and_focus(
        &self,
        plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    );
    fn dispatch_warp_pointer(&self, plan_id: u64, point: Point);
    fn dispatch_hide_with_focus_lifetime(
        &self,
        plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
        _lifetime: Option<[u32; 4]>,
    ) {
        self.dispatch_hide_and_focus(plan_id, hides, focus);
    }

    fn set_active_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
    );
    /// A command awaits this registration before committing the mode. Background
    /// registrations instead describe an already desired state.
    fn set_foreground_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
    ) {
        self.set_active_bindings_async(token, mode, keymap);
    }
    /// Finalize a foreground registration at Brain completion. A superseded
    /// candidate can veto success. Backends without staging have nothing to do.
    fn finish_foreground_bindings(&self, _token: CommandToken, _commit: bool) -> bool {
        true
    }
    fn request_full_refresh(&self, epoch: u64);
    fn close_window_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
    );
    fn close_with_lifetime(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
        _lifetime: Option<[u32; 4]>,
    ) {
        self.close_window_async(token, handle, quit_if_last);
    }
    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>);
    fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle);
    fn query_pointer_position_async(&self, token: CommandToken);
    /// Register the RPC only on the ready stream that originated the command.
    fn query_gnome_pointer(&self, _epoch: u64, _token: CommandToken) -> bool {
        false
    }
    fn adjust_volume_async(&self, token: CommandToken, op: VolumeOp);
    fn set_login_item_async(&self, token: CommandToken, enabled: bool);
    fn set_native_window_state_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    );
    fn set_native_state_with_lifetime(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
        _lifetime: Option<[u32; 4]>,
    ) {
        self.set_native_window_state_async(token, handle, op);
    }

    /// Propagates live runtime configuration toggles (e.g. `automatically-unhide-macos-hidden-apps`,
    /// `focus-follows-mouse`, `enable on|off`, `reload-config`) without blocking Brain (`TDD.md §6.1`).
    fn on_runtime_config_changed(&self, _cfg: RuntimeBackendConfig) {}

    /// Pushes a coalesced tray/menubar UI snapshot off-Brain (`TDD.md §6.1, §7.3.4`).
    fn update_tray_state(&self, _state: TrayMenuState) {}

    /// Unminimizes, raises, and focuses the unmanaged `AeroGrid` Settings window on the active
    /// desktop/workspace. `pid` must be non-zero; `handle` is optional (e.g. X11 resolves by PID).
    fn activate_settings_window(&self, _pid: u32, _handle: Option<PlatformWindowHandle>) {}

    /// Pushes an authoritative EWMH workspace/desktop/workarea snapshot off-Brain (`TDD.md §6.1, §8.2`).
    fn sync_ewmh_desktops(&self, _snapshot: WorkspaceDesktopSnapshot) {}

    /// Bounded synchronous unhide/restore for clean shutdown ONLY (never in POSIX signal handlers).
    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        timeout: Duration,
    ) -> RestoreSummary;
}

#[cfg(feature = "test-support")]
pub mod mock {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::backend::{
        CommandToken, FocusOp, NativeWindowStateOp, PlatformBackend, RecoveryEntry, RestoreSummary,
        RuntimeBackendConfig, TrayMenuState, VolumeOp, WindowHideOp, WindowShowMoveOp,
        WorkspaceDesktopSnapshot,
    };
    use crate::{BackendCapabilities, CompiledKeymap, PlatformWindowHandle, Point, Rect};

    /// Recorded non-blocking call issued against [`MockPlatformBackend`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum MockDispatch {
        ShowAndMove {
            plan_id: u64,
            ops: Vec<WindowShowMoveOp>,
        },
        HideAndFocus {
            plan_id: u64,
            hides: Vec<WindowHideOp>,
            focus: Option<FocusOp>,
        },
        WarpPointer {
            plan_id: u64,
            point: Point,
        },
        SetActiveBindings {
            token: CommandToken,
            mode: String,
            binding_count: usize,
        },
        RequestFullRefresh {
            epoch: u64,
        },
        CloseWindow {
            token: CommandToken,
            handle: PlatformWindowHandle,
            quit_if_last: bool,
        },
        FetchTitles {
            token: CommandToken,
            handles: Vec<PlatformWindowHandle>,
        },
        DumpDebugInfo {
            token: CommandToken,
            handle: PlatformWindowHandle,
        },
        QueryPointer {
            token: CommandToken,
        },
        AdjustVolume {
            token: CommandToken,
            op: VolumeOp,
        },
        SetLoginItem {
            token: CommandToken,
            enabled: bool,
        },
        SetNativeWindowState {
            token: CommandToken,
            handle: PlatformWindowHandle,
            op: NativeWindowStateOp,
        },
        RuntimeConfigChanged(RuntimeBackendConfig),
        TrayStateUpdated(Box<TrayMenuState>),
        EwmhDesktopsSynced(WorkspaceDesktopSnapshot),
        RestoreBlocking {
            entry_count: usize,
            timeout_ms: u64,
        },
    }

    #[derive(Debug, Default)]
    struct MockState {
        gnome_epoch: Option<u64>,
        gnome_queue_full: bool,
        dispatches: Vec<MockDispatch>,
        observed_rects: BTreeMap<PlatformWindowHandle, Rect>,
        hidden: BTreeMap<PlatformWindowHandle, bool>,
        focused: Option<PlatformWindowHandle>,
        pointer: Point,
        fail_restore_count: usize,
        last_runtime_config: Option<RuntimeBackendConfig>,
        last_tray_state: Option<TrayMenuState>,
        last_ewmh_desktops: Option<WorkspaceDesktopSnapshot>,
    }

    /// Deterministic in-memory `PlatformBackend` for L1/L4 vertical and fault-injection tests.
    ///
    /// Tracks real window geometry, hidden flags, focus, and pointer coordinates so tests assert
    /// concrete OS-boundary outcomes rather than vacuous call-count expectations (`AGENTS.md §2.4`).
    pub struct MockPlatformBackend {
        capabilities: BackendCapabilities,
        state: Mutex<MockState>,
        before_show: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        before_warp: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl std::fmt::Debug for MockPlatformBackend {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MockPlatformBackend")
                .field("state", &self.state)
                .finish_non_exhaustive()
        }
    }

    impl MockPlatformBackend {
        pub fn before_next_gnome_warp(&self, hook: impl FnOnce() + Send + 'static) {
            if let Ok(mut slot) = self.before_warp.lock() {
                *slot = Some(Box::new(hook));
            }
        }
        pub fn before_next_gnome_show(&self, hook: impl FnOnce() + Send + 'static) {
            if let Ok(mut slot) = self.before_show.lock() {
                *slot = Some(Box::new(hook));
            }
        }
        pub fn set_gnome_epoch(&self, epoch: u64) {
            if let Ok(mut state) = self.state.lock() {
                state.gnome_epoch = Some(epoch);
            }
        }
        pub fn set_gnome_queue_full(&self, full: bool) {
            if let Ok(mut state) = self.state.lock() {
                state.gnome_queue_full = full;
            }
        }
        pub fn new(capabilities: BackendCapabilities) -> Self {
            Self {
                capabilities,
                state: Mutex::new(MockState::default()),
                before_show: Mutex::new(None),
                before_warp: Mutex::new(None),
            }
        }

        pub fn set_fail_restore_count(&self, count: usize) {
            if let Ok(mut guard) = self.state.lock() {
                guard.fail_restore_count = count;
            }
        }

        pub fn dispatches(&self) -> Vec<MockDispatch> {
            self.state
                .lock()
                .map(|g| g.dispatches.clone())
                .unwrap_or_default()
        }

        pub fn observed_rect(&self, handle: PlatformWindowHandle) -> Option<Rect> {
            self.state
                .lock()
                .ok()
                .and_then(|g| g.observed_rects.get(&handle).copied())
        }

        pub fn is_hidden(&self, handle: PlatformWindowHandle) -> bool {
            self.state
                .lock()
                .ok()
                .and_then(|g| g.hidden.get(&handle).copied())
                .unwrap_or(false)
        }

        pub fn focused_window(&self) -> Option<PlatformWindowHandle> {
            self.state.lock().ok().and_then(|g| g.focused)
        }

        pub fn pointer_position(&self) -> Point {
            self.state.lock().map(|g| g.pointer).unwrap_or_default()
        }

        pub fn last_runtime_config(&self) -> Option<RuntimeBackendConfig> {
            self.state.lock().ok().and_then(|g| g.last_runtime_config)
        }

        pub fn last_tray_state(&self) -> Option<TrayMenuState> {
            self.state
                .lock()
                .ok()
                .and_then(|g| g.last_tray_state.clone())
        }

        pub fn last_ewmh_desktops(&self) -> Option<WorkspaceDesktopSnapshot> {
            self.state
                .lock()
                .ok()
                .and_then(|g| g.last_ewmh_desktops.clone())
        }
    }

    impl PlatformBackend for MockPlatformBackend {
        fn capabilities(&self) -> BackendCapabilities {
            self.capabilities
        }

        fn dispatch_gnome_show(
            &self,
            epoch: u64,
            plan_id: u64,
            ops: Vec<WindowShowMoveOp>,
            _restore_only: bool,
            admit: &dyn Fn() -> bool,
        ) -> bool {
            if let Some(hook) = self
                .before_show
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
            {
                hook();
            }
            if !self.state.lock().is_ok_and(|state| {
                !state.gnome_queue_full && state.gnome_epoch.is_none_or(|e| e == epoch)
            }) {
                return false;
            }
            if !admit() {
                return false;
            }
            self.dispatch_show_and_move(plan_id, ops);
            true
        }

        fn dispatch_gnome_hide(
            &self,
            epoch: u64,
            plan_id: u64,
            hides: Vec<WindowHideOp>,
            focus: Option<FocusOp>,
            admit: &dyn Fn() -> bool,
        ) -> bool {
            if !self.state.lock().is_ok_and(|state| {
                !state.gnome_queue_full && state.gnome_epoch.is_none_or(|e| e == epoch)
            }) {
                return false;
            }
            if !admit() {
                return false;
            }
            self.dispatch_hide_and_focus(plan_id, hides, focus);
            true
        }

        fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<WindowShowMoveOp>) {
            if let Ok(mut guard) = self.state.lock() {
                for op in &ops {
                    if op.unhide {
                        guard.hidden.insert(op.handle, false);
                    }
                    guard.observed_rects.insert(op.handle, op.target_rect);
                }
                guard
                    .dispatches
                    .push(MockDispatch::ShowAndMove { plan_id, ops });
            }
        }

        fn dispatch_hide_and_focus(
            &self,
            plan_id: u64,
            hides: Vec<WindowHideOp>,
            focus: Option<FocusOp>,
        ) {
            if let Ok(mut guard) = self.state.lock() {
                for hide in &hides {
                    guard.hidden.insert(hide.handle, true);
                }
                if let Some(focus_op) = focus {
                    guard.focused = focus_op.target;
                }
                guard.dispatches.push(MockDispatch::HideAndFocus {
                    plan_id,
                    hides,
                    focus,
                });
            }
        }

        fn dispatch_gnome_warp(
            &self,
            epoch: u64,
            plan_id: u64,
            point: Point,
            admit: &dyn Fn() -> bool,
        ) -> bool {
            if let Some(hook) = self
                .before_warp
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
            {
                hook();
            }
            let Ok(mut state) = self.state.lock() else {
                return false;
            };
            if state.gnome_queue_full || state.gnome_epoch.is_some_and(|e| e != epoch) || !admit() {
                return false;
            }
            state.pointer = point;
            state
                .dispatches
                .push(MockDispatch::WarpPointer { plan_id, point });
            true
        }

        fn dispatch_warp_pointer(&self, plan_id: u64, point: Point) {
            if let Ok(mut guard) = self.state.lock() {
                guard.pointer = point;
                guard
                    .dispatches
                    .push(MockDispatch::WarpPointer { plan_id, point });
            }
        }

        fn set_active_bindings_async(
            &self,
            token: CommandToken,
            mode: &str,
            keymap: Arc<CompiledKeymap>,
        ) {
            if let Ok(mut guard) = self.state.lock() {
                guard.dispatches.push(MockDispatch::SetActiveBindings {
                    token,
                    mode: mode.to_owned(),
                    binding_count: keymap.bindings.len(),
                });
            }
        }

        fn request_full_refresh(&self, epoch: u64) {
            if let Ok(mut guard) = self.state.lock() {
                guard
                    .dispatches
                    .push(MockDispatch::RequestFullRefresh { epoch });
            }
        }

        fn close_window_async(
            &self,
            token: CommandToken,
            handle: PlatformWindowHandle,
            quit_if_last: bool,
        ) {
            if let Ok(mut guard) = self.state.lock() {
                guard.dispatches.push(MockDispatch::CloseWindow {
                    token,
                    handle,
                    quit_if_last,
                });
            }
        }

        fn fetch_window_titles_async(
            &self,
            token: CommandToken,
            handles: Vec<PlatformWindowHandle>,
        ) {
            if let Ok(mut guard) = self.state.lock() {
                guard
                    .dispatches
                    .push(MockDispatch::FetchTitles { token, handles });
            }
        }

        fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle) {
            if let Ok(mut guard) = self.state.lock() {
                guard
                    .dispatches
                    .push(MockDispatch::DumpDebugInfo { token, handle });
            }
        }

        fn query_gnome_pointer(&self, epoch: u64, token: CommandToken) -> bool {
            let Ok(mut state) = self.state.lock() else {
                return false;
            };
            if state.gnome_queue_full || state.gnome_epoch != Some(epoch) {
                return false;
            }
            state.dispatches.push(MockDispatch::QueryPointer { token });
            true
        }

        fn query_pointer_position_async(&self, token: CommandToken) {
            if let Ok(mut guard) = self.state.lock() {
                guard.dispatches.push(MockDispatch::QueryPointer { token });
            }
        }

        fn adjust_volume_async(&self, token: CommandToken, op: VolumeOp) {
            if let Ok(mut guard) = self.state.lock() {
                guard
                    .dispatches
                    .push(MockDispatch::AdjustVolume { token, op });
            }
        }

        fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
            if let Ok(mut guard) = self.state.lock() {
                guard
                    .dispatches
                    .push(MockDispatch::SetLoginItem { token, enabled });
            }
        }

        fn set_native_window_state_async(
            &self,
            token: CommandToken,
            handle: PlatformWindowHandle,
            op: NativeWindowStateOp,
        ) {
            if let Ok(mut guard) = self.state.lock() {
                guard
                    .dispatches
                    .push(MockDispatch::SetNativeWindowState { token, handle, op });
            }
        }

        fn on_runtime_config_changed(&self, cfg: RuntimeBackendConfig) {
            if let Ok(mut guard) = self.state.lock() {
                guard.last_runtime_config = Some(cfg);
                guard
                    .dispatches
                    .push(MockDispatch::RuntimeConfigChanged(cfg));
            }
        }

        fn update_tray_state(&self, state: TrayMenuState) {
            if let Ok(mut guard) = self.state.lock() {
                guard.last_tray_state = Some(state.clone());
                guard
                    .dispatches
                    .push(MockDispatch::TrayStateUpdated(Box::new(state)));
            }
        }

        fn sync_ewmh_desktops(&self, snapshot: WorkspaceDesktopSnapshot) {
            if let Ok(mut guard) = self.state.lock() {
                guard.last_ewmh_desktops = Some(snapshot.clone());
                guard
                    .dispatches
                    .push(MockDispatch::EwmhDesktopsSynced(snapshot));
            }
        }

        fn restore_all_windows_blocking(
            &self,
            entries: &[RecoveryEntry],
            timeout: Duration,
        ) -> RestoreSummary {
            let Ok(mut guard) = self.state.lock() else {
                return RestoreSummary {
                    restored: 0,
                    failed: entries.len(),
                };
            };
            let failed = guard.fail_restore_count.min(entries.len());
            let restored = entries.len().saturating_sub(failed);
            for entry in entries.iter().take(restored) {
                guard.hidden.insert(entry.handle, false);
                guard
                    .observed_rects
                    .insert(entry.handle, entry.restore_rect);
            }
            let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
            guard.dispatches.push(MockDispatch::RestoreBlocking {
                entry_count: entries.len(),
                timeout_ms,
            });
            RestoreSummary { restored, failed }
        }
    }
}
