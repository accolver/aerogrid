//! Complete pure-Rust macOS `PlatformBackend` engine (`TDD.md §7`, `C2`, `C3`, `H1`–`H8`, `M1`, `M3`).
//!
//! Wires [`WorkerMailbox`], [`EuiSessionState`], [`WindowLayerCache`], [`NativeTabTracker`],
//! [`corner`], [`keymap`], [`recovery`], and [`aero_classify::macos`] behind an abstract
//! [`MacOsSystemDriver`] trait so the entire macOS state machine compiles and runs full L4
//! adversarial tests across Linux, macOS, and Windows while Slice 2B plugs thin `objc2` FFI
//! directly behind [`MacOsSystemDriver`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aero_classify::WindowDecision;
use aero_classify::macos::{
    KnownBundleId, LOCK_SCREEN_BUNDLE_ID, MacosAxSnapshot, MacosHiddenAppPolicy,
    MacosNativeWindowState, MacosWindowLevel, classify_macos_window_full,
};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, Clock, CommandToken, CompiledKeymap, FocusOp, MonitorInfo,
    NativeWindowStateOp, PlatformBackend, PlatformError, PlatformEvent, PlatformWindowHandle,
    Point, PointerHit, RecoveryEntry, Rect, RestoreSummary, RpcPayload, RuntimeBackendConfig,
    SimInstant, Size, TrayAction, TrayMenuState, VolumeOp, WindowCreationInfo, WindowHideOp,
    WindowShowMoveOp,
};

use crate::corner::{RawMacOsDisplay, normalize_macos_monitors, plan_with_inset};
use crate::eui::{
    AxCallResult, AxErrorCode, AxErrorDisposition, AxFrameOps, AxGeometryExecOutcome,
    EUI_IDLE_RESTORE_US, EuiSessionState, EuiState, classify_ax_error,
};
use crate::keymap::{CarbonHotkeySpec, compile_carbon_keymap, format_register_hotkey_error};
use crate::layer_cache::{LayerCacheProbe, WindowLayerCache};
use crate::mailbox::{PushControlError, WorkerControlOp, WorkerMailbox};
use crate::recovery::{MacOsRecoveryDecision, MacOsRecoveryMonitor, decide_macos_recovery_action};
use crate::tabs::{NativeTabTracker, ObservedTabWindow};

/// Callback invoked by [`MacOsEngine`] to deliver [`PlatformEvent`]s into Lane 1 of the Brain actor.
pub type MacOsEventSink = Arc<dyn Fn(PlatformEvent) + Send + Sync>;

/// Outcome of scheduling a Per-PID mailbox drain on [`MacOsSystemDriver`] (`H7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidDrainSchedule {
    /// Signaled asynchronously onto the owning Per-PID `CFRunLoop` worker thread.
    AsyncScheduled,
    /// Synchronous simulator mode: caller drains inline on the current thread.
    RunInline,
    /// Live worker pool is unavailable or shutting down: drop without executing AX off-worker (`H7`).
    DroppedUnavailable,
}

/// Detailed outcome of [`MacOsEngine::on_window_discovered_detailed`] (`C5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsDiscoveryOutcome {
    /// Window passed classification and was registered in `WorldState`.
    Registered,
    /// Stage 0: left mouse button is down; parked in `deferred_stage0` until mouse-up (`#1001`).
    DeferredStage0,
    /// Filtered out (self-PID, lock screen, zero `cg_window_id`, popup, ignored, or timed out).
    Ignored,
}

/// Callback invoked when asynchronous Main-Queue Carbon hotkey replacement completes.
pub type HotkeyReplaceDoneCb = Box<dyn FnOnce(Vec<(CarbonHotkeySpec, i32)>) + Send>;

/// Callback invoked when asynchronous volume adjustment completes.
pub type VolumeAdjustDoneCb =
    Box<dyn FnOnce(Result<(Option<u8>, Option<bool>), PlatformError>) + Send>;

/// Startup configuration for [`MacOsEngine`].
#[derive(Debug, Clone)]
pub struct MacOsEngineConfig {
    /// Current daemon PID (filtered out in Stage 1 to prevent self-AX deadlocks, `TDD.md §7.3.1`).
    pub self_pid: u32,
    /// Startup-frozen `experimental-native-tabs` toggle (`TDD.md §7.3.2`, `H5`).
    pub experimental_native_tabs: bool,
    /// Policy for macOS `Cmd+H` hidden apps (`automatically-unhide-macos-hidden-apps`).
    pub hidden_app_policy: MacosHiddenAppPolicy,
    /// Initial normalized monitors (can also be supplied via `on_display_reconfigured`).
    pub initial_monitors: Vec<MonitorInfo>,
}

/// Thin OS driver boundary implemented by `objc2` FFI on macOS (Slice 2B) and deterministic
/// in-memory simulators in L2/L4 tests (Slice 2A).
pub trait MacOsSystemDriver: Send + Sync {
    /// Thread-safe left mouse button query (`CGEventSourceButtonState(CombinedSession, Left)`).
    fn is_left_mouse_button_down(&self) -> bool;

    /// Returns strictly `(cg_window_id, kCGWindowLayer)` tuples (zero titles/owner names, `TDD.md §7.3.1`).
    fn cg_window_layer_snapshot(&self) -> Vec<(u32, i32)>;

    /// Returns `(major, minor)` macOS version for Sequoia `15.0–15.1` `-9868` hotkey diagnostics.
    fn macos_version(&self) -> Option<(u32, u32)>;

    /// Unregisters previous Carbon hotkeys before registering `specs`; returns failed `(spec, OSStatus)` pairs.
    fn replace_carbon_hotkeys(&self, specs: &[CarbonHotkeySpec]) -> Vec<(CarbonHotkeySpec, i32)>;

    // --- Per-PID AX primitives ---
    fn ax_get_enhanced_user_interface(&self, pid: u32) -> AxCallResult<bool>;
    fn ax_set_enhanced_user_interface(&self, pid: u32, enabled: bool) -> AxCallResult<()>;
    fn ax_set_window_size(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
        size: Size,
    ) -> AxCallResult<()>;
    fn ax_set_window_position(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
        origin: Point,
    ) -> AxCallResult<()>;
    fn ax_get_window_frame(&self, pid: u32, handle: PlatformWindowHandle) -> AxCallResult<Rect>;
    fn ax_raise_and_make_main(&self, pid: u32, handle: PlatformWindowHandle) -> AxCallResult<()>;
    fn ax_close_window(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
    ) -> AxCallResult<bool>;
    fn ax_fetch_window_title(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
    ) -> AxCallResult<Option<String>>;
    fn ax_dump_window_debug_info(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
    ) -> AxCallResult<String>;
    fn minimized(&self, _pid: u32, _handle: PlatformWindowHandle) -> Option<bool> {
        None
    }
    fn manager_minimize(&self, _pid: u32, _handle: PlatformWindowHandle, _desired: bool) -> bool {
        false
    }
    fn ax_set_native_window_state(
        &self,
        _pid: u32,
        _handle: PlatformWindowHandle,
        _op: NativeWindowStateOp,
    ) -> AxCallResult<(bool, bool)> {
        AxCallResult::err(AxErrorCode::AttributeUnsupported, 0)
    }
    fn ax_unsubscribe_window(&self, pid: u32, handle: PlatformWindowHandle);
    fn ax_subscribe_window(&self, pid: u32, handle: PlatformWindowHandle);

    /// Asynchronous Main-Queue `NSRunningApplication::unhide()` for `automatically-unhide-macos-hidden-apps` (`C4`).
    fn unhide_app_on_main_thread_async(&self, _pid: u32) {}

    /// Main-thread `NSRunningApplication::activateWithOptions(ActivateIgnoringOtherApps)`.
    ///
    /// `still_current` MUST be evaluated on the main thread right before activation (`H7` 3-point check).
    fn activate_app_on_main_thread(
        &self,
        pid: u32,
        focus_gen: u64,
        still_current: Box<dyn FnOnce() -> bool + Send>,
    ) -> bool;

    fn warp_pointer(&self, point: Point);
    fn query_pointer_position(&self) -> Result<Point, PlatformError>;
    fn adjust_volume(&self, op: VolumeOp) -> Result<(Option<u8>, Option<bool>), PlatformError>;
    fn set_login_item(&self, enabled: bool) -> Result<bool, PlatformError>;

    /// Reads anti-PID-recycling process start timestamp in microseconds (`PROC_PIDTBSDINFO`).
    fn process_start_time_us(&self, pid: u32) -> Option<u64>;

    // --- Asynchronous / Multi-Threaded Hooks for Live macOS Driver (`C1`, `C3`, `H1`, `M3`) ---

    /// Signals the owning Per-PID `CFRunLoop` worker thread to call [`MacOsEngine::drain_pid_worker`].
    ///
    /// Live macOS drivers MUST return [`PidDrainSchedule::AsyncScheduled`] or
    /// [`PidDrainSchedule::DroppedUnavailable`] (NEVER [`PidDrainSchedule::RunInline`], `H7`).
    fn schedule_pid_drain(&self, _pid: u32) -> PidDrainSchedule {
        PidDrainSchedule::RunInline
    }

    /// Arms a 100 ms per-PID `CFRunLoopTimer` calling [`MacOsEngine::sweep_pid_eui_restore`].
    fn arm_pid_eui_restore_timer(&self, _pid: u32) {}

    /// Offloads Stage-0 deferred window registrations from the Main Thread (`NSEvent` mouse-up)
    /// onto each owning PID's worker thread so Main Thread never blocks on AX/CG IPC (`C1`).
    fn schedule_stage0_flush(&self, _windows: Vec<PendingMacOsWindow>) -> bool {
        false
    }

    /// Callback-driven Main-Queue Carbon hotkey replacement (zero `exec_sync`, `C3`).
    fn replace_carbon_hotkeys_async(
        &self,
        specs: Vec<CarbonHotkeySpec>,
        on_done: HotkeyReplaceDoneCb,
    ) {
        on_done(self.replace_carbon_hotkeys(&specs));
    }

    /// Callback-driven Main-Queue app activation (zero `exec_sync`, exact 3-point `H7` check, `C3`).
    fn activate_app_on_main_thread_async(
        &self,
        pid: u32,
        focus_gen: u64,
        still_current: Box<dyn FnOnce() -> bool + Send>,
        on_done: Box<dyn FnOnce(bool) + Send>,
    ) {
        on_done(self.activate_app_on_main_thread(pid, focus_gen, still_current));
    }

    /// Off-Brain pointer position query (`C3`).
    fn query_pointer_position_async(
        &self,
        on_done: Box<dyn FnOnce(Result<Point, PlatformError>) + Send>,
    ) {
        on_done(self.query_pointer_position());
    }

    /// Off-Brain volume adjustment (`C3`).
    fn adjust_volume_async(&self, op: VolumeOp, on_done: VolumeAdjustDoneCb) {
        on_done(self.adjust_volume(op));
    }

    /// Off-Brain login-item toggle (`C3`).
    fn set_login_item_async(
        &self,
        enabled: bool,
        on_done: Box<dyn FnOnce(Result<bool, PlatformError>) + Send>,
    ) {
        on_done(self.set_login_item(enabled));
    }

    /// Triggers off-Brain live monitor + window re-enumeration on `request_full_refresh` (`M3`).
    fn request_full_refresh_async(&self, _epoch: u64) -> bool {
        false
    }

    /// Propagates dynamic `focus-follows-mouse` global monitor toggle onto the macOS Main Thread (`C6`).
    fn on_focus_follows_mouse_changed(&self, _enabled: bool) {}

    /// Pushes a coalesced tray/menubar UI snapshot onto the macOS Main Thread (`C3`, `M3`).
    fn update_tray_state(&self, _state: TrayMenuState) {}

    /// Notifies the macOS Main Thread to schedule a debounced Secure Event Input probe (`C4`).
    fn on_ax_focused_window_changed(&self) {}

    /// Optional parallel per-PID recovery override for live macOS (`C1`): uses fresh per-PID
    /// `AXUIElementCreateApplication` + `std::thread::scope` rather than cross-thread `thread_local!` caches.
    fn restore_windows_blocking_override(
        &self,
        _entries: &[RecoveryEntry],
        _monitors: &[MacOsRecoveryMonitor],
        _timeout: Duration,
    ) -> Option<RestoreSummary> {
        None
    }
}

/// Discovered window metadata supplied to [`MacOsEngine::on_window_discovered`].
#[derive(Debug, Clone)]
pub struct DiscoveredMacOsWindow {
    pub pid: u32,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub frame: Rect,
    pub app_is_hidden: bool,
    pub snapshot: MacosAxSnapshot,
    pub tab_fingerprint: Option<aero_classify::macos::AxNativeTabGroupFingerprint>,
}

/// Keep the original observation across mouse-up deferral and worker revalidation.
#[derive(Debug, Clone)]
pub struct PendingMacOsWindow {
    pub window: DiscoveredMacOsWindow,
    /// A live `AXWindowCreated` or a foreground launch scan, never adoption.
    pub created: bool,
}

/// A launch notification can precede activation, or arrive after AX already
/// saw the first window. Keep evidence local to this worker generation.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LaunchScan {
    #[default]
    Unseen,
    AwaitingActivation,
    AwaitingAdoption,
    Settled,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppScan {
    Launch,
    Inventory,
    Activation,
    Retry,
    Unhide,
}

#[cfg(any(target_os = "macos", test))]
impl LaunchScan {
    pub(crate) fn awaiting_scan(self) -> bool {
        matches!(self, Self::AwaitingActivation | Self::AwaitingAdoption)
    }

    pub(crate) fn visibility_changed(&mut self) {
        *self = if self.awaiting_scan() {
            Self::AwaitingAdoption
        } else {
            Self::Settled
        };
    }

    /// `None` postpones enumeration until activation or one bounded worker retry.
    /// A worker which has seen inventory cannot be promoted by a late launch.
    pub(crate) fn begin(
        &mut self,
        source: AppScan,
        foreground: bool,
        hidden: bool,
    ) -> Option<bool> {
        let launch = matches!(
            (*self, source),
            (Self::Unseen, AppScan::Launch)
                | (
                    Self::AwaitingActivation,
                    AppScan::Activation | AppScan::Retry
                )
        );
        if launch && source == AppScan::Launch && !hidden && !foreground {
            *self = Self::AwaitingActivation;
            return None;
        }
        *self = Self::Settled;
        Some(launch && foreground && !hidden)
    }
}

struct DriverPidAxOps<'a, D: MacOsSystemDriver> {
    driver: &'a D,
    pid: u32,
}

impl<D: MacOsSystemDriver> AxFrameOps for DriverPidAxOps<'_, D> {
    fn get_enhanced_user_interface(&mut self) -> AxCallResult<bool> {
        self.driver.ax_get_enhanced_user_interface(self.pid)
    }

    fn set_enhanced_user_interface(&mut self, enabled: bool) -> AxCallResult<()> {
        self.driver
            .ax_set_enhanced_user_interface(self.pid, enabled)
    }

    fn set_window_size(&mut self, handle: PlatformWindowHandle, size: Size) -> AxCallResult<()> {
        self.driver.ax_set_window_size(self.pid, handle, size)
    }

    fn set_window_position(
        &mut self,
        handle: PlatformWindowHandle,
        origin: Point,
    ) -> AxCallResult<()> {
        self.driver.ax_set_window_position(self.pid, handle, origin)
    }

    fn get_window_frame(&mut self, handle: PlatformWindowHandle) -> AxCallResult<Rect> {
        self.driver.ax_get_window_frame(self.pid, handle)
    }
}

/// Bounded Stage-0 drag-out deferral map cap (`H4`).
const MAX_DEFERRED_STAGE0: usize = 256;
/// Deduplication window (`250 ms`) absorbing duplicate `NSWorkspaceDidHide` + `AXApplicationHidden` (`C4`).
const UNHIDE_DEDUP_US: u64 = 250_000;
/// Sliding window (`2 s`) counting repeated re-hides before tripping the per-PID circuit breaker (`C4`).
const UNHIDE_BREAKER_WINDOW_US: u64 = 2_000_000;
/// Maximum auto-unhide attempts within `UNHIDE_BREAKER_WINDOW_US` before `30 s` cooldown (`C4`).
const UNHIDE_MAX_IN_WINDOW: u32 = 3;
/// Cooldown duration (`30 s`) after tripping the per-PID auto-unhide circuit breaker (`C4`).
const UNHIDE_COOLDOWN_US: u64 = 30_000_000;

#[derive(Debug, Clone, Default)]
struct PidUnhideBreaker {
    last_attempt: Option<SimInstant>,
    recent_attempts: VecDeque<SimInstant>,
    suppressed_until: Option<SimInstant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnhideOutcome {
    Dispatched,
    Deduplicated,
    SuppressedByBreaker,
    DisabledOrUnmanaged,
}

impl PidUnhideBreaker {
    /// True sliding-window check (`L2`): deduplicates within `250 ms` and trips a `30 s` cooldown
    /// if `>= 3` attempts occurred within the preceding `2 s` window (`C4`).
    fn check_and_record(&mut self, now: SimInstant) -> (UnhideOutcome, bool) {
        if let Some(until) = self.suppressed_until {
            if now < until {
                return (UnhideOutcome::SuppressedByBreaker, false);
            }
            self.suppressed_until = None;
            self.recent_attempts.clear();
        }
        if let Some(last) = self.last_attempt
            && now.saturating_duration_since_us(last) < UNHIDE_DEDUP_US
        {
            return (UnhideOutcome::Deduplicated, false);
        }
        while let Some(&oldest) = self.recent_attempts.front() {
            if now.saturating_duration_since_us(oldest) > UNHIDE_BREAKER_WINDOW_US {
                let _ = self.recent_attempts.pop_front();
            } else {
                break;
            }
        }
        if self.recent_attempts.len() >= usize::try_from(UNHIDE_MAX_IN_WINDOW).unwrap_or(3) {
            self.suppressed_until = Some(now.saturating_add_us(UNHIDE_COOLDOWN_US));
            self.last_attempt = Some(now);
            return (UnhideOutcome::SuppressedByBreaker, true);
        }
        self.recent_attempts.push_back(now);
        self.last_attempt = Some(now);
        (UnhideOutcome::Dispatched, false)
    }
}

struct PidWorker {
    mailbox: Mutex<WorkerMailbox>,
    eui: Mutex<EuiSessionState>,
    tabs: Mutex<NativeTabTracker>,
    windows: Mutex<BTreeSet<PlatformWindowHandle>>,
}

impl PidWorker {
    fn new(experimental_native_tabs: bool) -> Self {
        Self {
            mailbox: Mutex::new(WorkerMailbox::new()),
            eui: Mutex::new(EuiSessionState::new()),
            tabs: Mutex::new(NativeTabTracker::new(experimental_native_tabs)),
            windows: Mutex::new(BTreeSet::new()),
        }
    }
}

/// Fast global metadata guarded by `MacOsEngine::state` — NEVER held across blocking AX/CG
/// driver calls, per-PID `eui` locks, or `event_sink` callbacks (`H3`).
struct MacOsEngineState {
    monitors: Vec<MonitorInfo>,
    workers: BTreeMap<u32, Arc<PidWorker>>,
    manager_minimized: BTreeSet<PlatformWindowHandle>,
    handle_to_pid: BTreeMap<PlatformWindowHandle, u32>,
    lifetimes: BTreeMap<PlatformWindowHandle, aero_platform::backend::OneShotPermit>,
    deferred_stage0: BTreeMap<u32, PendingMacOsWindow>,
    last_known_native_focused: Option<PlatformWindowHandle>,
    hidden_pids: BTreeSet<u32>,
    unhide_breakers: BTreeMap<u32, PidUnhideBreaker>,
}

struct TitleGatherState {
    ordered_handles: Vec<PlatformWindowHandle>,
    collected: BTreeMap<PlatformWindowHandle, Option<String>>,
    pending_pids: BTreeSet<u32>,
}

type CompletedTitleGather = (CommandToken, Vec<(PlatformWindowHandle, Option<String>)>);

/// Pure-Rust macOS `PlatformBackend` engine (`TDD.md §7`).
pub struct MacOsEngine<D: MacOsSystemDriver> {
    driver: Arc<D>,
    clock: Arc<dyn Clock>,
    event_sink: MacOsEventSink,
    cfg: MacOsEngineConfig,
    parking_inset: i32,
    resize_park_display: AtomicU32,
    automatically_unhide: AtomicBool,
    latest_focus_gen: Arc<AtomicU64>,
    current_keymap_gen: AtomicU64,
    current_topology_epoch: AtomicU64,
    max_seen_plan_epoch: AtomicU64,
    all_stopped: AtomicBool,
    layer_cache: Mutex<WindowLayerCache>,
    pending_title_gathers: Mutex<BTreeMap<CommandToken, TitleGatherState>>,
    /// Serializes registration and destruction state mutation + non-blocking `event_sink`
    /// emission so a dying worker can never re-insert a handle after `on_app_terminated` or let
    /// `WindowDestroyed` overtake creation or discovery. Always acquired BEFORE `self.state`, never
    /// held across AX IPC.
    lifecycle_emit_lock: Mutex<()>,
    state: Arc<Mutex<MacOsEngineState>>,
}

impl<D: MacOsSystemDriver> std::fmt::Debug for MacOsEngine<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacOsEngine")
            .field("self_pid", &self.cfg.self_pid)
            .field(
                "experimental_native_tabs",
                &self.cfg.experimental_native_tabs,
            )
            .finish_non_exhaustive()
    }
}

impl<D: MacOsSystemDriver> MacOsEngine<D> {
    #[must_use]
    pub fn new(
        driver: Arc<D>,
        clock: Arc<dyn Clock>,
        event_sink: MacOsEventSink,
        cfg: MacOsEngineConfig,
    ) -> Self {
        let initial_monitors = cfg.initial_monitors.clone();
        let initial_unhide = matches!(
            cfg.hidden_app_policy,
            MacosHiddenAppPolicy::AutomaticallyUnhide
        );
        Self {
            driver,
            clock,
            event_sink,
            cfg,
            parking_inset: 1,
            resize_park_display: AtomicU32::new(0),
            automatically_unhide: AtomicBool::new(initial_unhide),
            latest_focus_gen: Arc::new(AtomicU64::new(0)),
            current_keymap_gen: AtomicU64::new(0),
            current_topology_epoch: AtomicU64::new(1),
            max_seen_plan_epoch: AtomicU64::new(1),
            all_stopped: AtomicBool::new(false),
            layer_cache: Mutex::new(WindowLayerCache::new()),
            pending_title_gathers: Mutex::new(BTreeMap::new()),
            lifecycle_emit_lock: Mutex::new(()),
            state: Arc::new(Mutex::new(MacOsEngineState {
                monitors: initial_monitors,
                workers: BTreeMap::new(),
                manager_minimized: BTreeSet::new(),
                handle_to_pid: BTreeMap::new(),
                lifetimes: BTreeMap::new(),
                deferred_stage0: BTreeMap::new(),
                last_known_native_focused: None,
                hidden_pids: BTreeSet::new(),
                unhide_breakers: BTreeMap::new(),
            })),
        }
    }

    /// Publish the display selected by the main-thread screen snapshot.
    /// Zero disables the trial, including clamshell mode.
    pub fn set_resize_park_display(&self, display: u32) {
        self.resize_park_display.store(display, Ordering::SeqCst);
    }

    /// Capture the main-thread measurement once, before sharing the engine.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn with_standard_title_bar(mut self, height: f64) -> Self {
        self.parking_inset = crate::corner::round_f64_to_i32(height).max(1);
        self
    }

    /// Capabilities matching `TDD.md §6.1` and `TargetProfile::MacOs.default_capabilities()` (`H1`).
    #[must_use]
    pub const fn macos_capabilities() -> BackendCapabilities {
        BackendCapabilities::MODAL_SINGLE_KEYS
            .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
            .union(BackendCapabilities::POINTER_WARP)
            .union(BackendCapabilities::POINTER_QUERY)
            .union(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
            .union(BackendCapabilities::NATIVE_FULLSCREEN)
            .union(BackendCapabilities::NATIVE_MINIMIZE)
            .union(BackendCapabilities::VOLUME_CONTROL)
            .union(BackendCapabilities::LOGIN_ITEM)
            .union(BackendCapabilities::TRAY_ICON)
    }

    fn get_or_create_worker(&self, pid: u32) -> Option<Arc<PidWorker>> {
        let mut st = self.state.lock().ok()?;
        let worker = st
            .workers
            .entry(pid)
            .or_insert_with(|| Arc::new(PidWorker::new(self.cfg.experimental_native_tabs)));
        Some(Arc::clone(worker))
    }

    fn get_worker(&self, pid: u32) -> Option<Arc<PidWorker>> {
        self.state.lock().ok()?.workers.get(&pid).cloned()
    }

    /// Registers a newly discovered macOS window through the full 5-stage pipeline (`TDD.md §7.3.1`),
    /// returning `true` iff the window was registered immediately.
    pub fn on_window_discovered(&self, win: DiscoveredMacOsWindow) -> bool {
        self.on_window_discovered_detailed(win) == MacOsDiscoveryOutcome::Registered
    }

    /// Registers a newly discovered macOS window through the full 5-stage pipeline (`TDD.md §7.3.1`),
    /// distinguishing Stage-0 deferral (`#1001`) from permanent ignore so live Per-PID workers can
    /// subscribe `AXUIElementDestroyed` on deferred windows and evict ignored handles (`C5`).
    pub fn on_window_discovered_detailed(
        &self,
        win: DiscoveredMacOsWindow,
    ) -> MacOsDiscoveryOutcome {
        self.on_window_discovered_detailed_if_alive(win, &|| true)
    }

    /// Variant of [`Self::on_window_discovered_detailed`] that re-verifies `is_alive()` inside
    /// `lifecycle_emit_lock` + `self.state` so a worker racing with `on_app_terminated` cannot
    /// re-insert a zombie window into `deferred_stage0` or `handle_to_pid`.
    pub fn on_window_discovered_detailed_if_alive(
        &self,
        win: DiscoveredMacOsWindow,
        is_alive: &dyn Fn() -> bool,
    ) -> MacOsDiscoveryOutcome {
        self.on_window_observed_if_alive(
            PendingMacOsWindow {
                window: win,
                created: false,
            },
            is_alive,
        )
    }

    pub(crate) fn on_window_observed_if_alive(
        &self,
        mut pending: PendingMacOsWindow,
        is_alive: &dyn Fn() -> bool,
    ) -> MacOsDiscoveryOutcome {
        let win = &pending.window;
        let cg_wid = win.snapshot.cg_window_id;
        if win.pid == self.cfg.self_pid || win.app_id == LOCK_SCREEN_BUNDLE_ID || cg_wid == 0 {
            return MacOsDiscoveryOutcome::Ignored;
        }

        if self.driver.is_left_mouse_button_down() {
            let Ok(_emit_guard) = self.lifecycle_emit_lock.lock() else {
                return MacOsDiscoveryOutcome::Ignored;
            };
            if let Ok(mut st) = self.state.lock() {
                if !is_alive() {
                    return MacOsDiscoveryOutcome::Ignored;
                }
                if !st.deferred_stage0.contains_key(&cg_wid)
                    && st.deferred_stage0.len() >= MAX_DEFERRED_STAGE0
                {
                    let _ = st.deferred_stage0.pop_first();
                }
                // A rescan or duplicate AX notification must not change the first
                // observation into a launch while the window is being dragged.
                if let Some(first) = st.deferred_stage0.get(&cg_wid)
                    && first.window.pid == win.pid
                {
                    pending.created = first.created && !first.window.app_is_hidden;
                }
                st.deferred_stage0.insert(cg_wid, pending);
                return MacOsDiscoveryOutcome::DeferredStage0;
            }
            return MacOsDiscoveryOutcome::Ignored;
        }

        if self.register_window_now_if_alive(&mut pending.window, pending.created, is_alive) {
            MacOsDiscoveryOutcome::Registered
        } else {
            MacOsDiscoveryOutcome::Ignored
        }
    }

    /// Returns `true` iff `handle` is currently tracked as a managed window (`C4`).
    #[must_use]
    pub fn is_window_tracked(&self, handle: PlatformWindowHandle) -> bool {
        self.state
            .lock()
            .is_ok_and(|st| st.handle_to_pid.contains_key(&handle))
    }

    /// Marks the entire engine and all Per-PID mailboxes stopped during clean shutdown (`C4`, `H1`)
    /// so no late worker can execute `exec_pid_hide` or `exec_pid_focus` concurrently with restore.
    pub fn mark_all_stopped(&self) {
        self.all_stopped.store(true, Ordering::SeqCst);
        let workers: Vec<Arc<PidWorker>> = self
            .state
            .lock()
            .map(|st| st.workers.values().cloned().collect())
            .unwrap_or_default();
        for w in workers {
            if let Ok(mb) = w.mailbox.lock() {
                mb.mark_stopped();
            }
        }
    }

    /// Installs the initial startup mode's Carbon hotkeys asynchronously on the Main Queue,
    /// advancing `current_keymap_gen` and invoking `on_warnings` with any formatted OS diagnostics.
    pub fn install_initial_keymap(
        &self,
        keymap: &CompiledKeymap,
        on_warnings: impl FnOnce(Vec<String>) + Send + 'static,
    ) {
        let keymap_gen = self.current_keymap_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let specs = compile_carbon_keymap(keymap, keymap_gen);
        let macos_ver = self.driver.macos_version();
        self.driver.replace_carbon_hotkeys_async(
            specs,
            Box::new(move |failed| {
                let warnings: Vec<String> = failed
                    .into_iter()
                    .map(|(spec, status)| {
                        format_register_hotkey_error(
                            &spec.raw_notation,
                            spec.modifiers,
                            status,
                            macos_ver,
                        )
                    })
                    .collect();
                on_warnings(warnings);
            }),
        );
    }

    /// Returns a snapshot of the engine's current normalized displays.
    #[must_use]
    pub fn current_monitors(&self) -> Vec<MonitorInfo> {
        self.state
            .lock()
            .map(|st| st.monitors.clone())
            .unwrap_or_default()
    }

    fn recovery_monitors(&self) -> Vec<MacOsRecoveryMonitor> {
        self.current_monitors()
            .into_iter()
            .map(|m| MacOsRecoveryMonitor {
                display_id: m.id,
                rect: m.work_area,
                is_visible_work_area: true,
            })
            .collect()
    }

    /// Forwards a global `LeftMouseDown` click coordinate into Brain (`H4`, `TDD.md §7.2`).
    pub fn on_left_mouse_down(&self, point: Point, alt: bool) {
        (self.event_sink)(PlatformEvent::LeftMouseDown {
            alt,
            point,
            at: self.clock.now(),
        });
    }

    /// Flushes any Stage-0 windows deferred while the left mouse button was held (`#1001`) and
    /// optionally emits [`PlatformEvent::LeftMouseUp`] with the live drop coordinate (`C1`, `H3`).
    ///
    /// On live macOS (`C1`), offloads classification & `AXObserver` subscription onto each owning
    /// PID's worker thread so the Main Thread never blocks on AX or `CGWindowList` IPC.
    pub fn on_left_mouse_up_at(&self, point: Option<Point>) -> usize {
        if let Some(pt) = point {
            (self.event_sink)(PlatformEvent::LeftMouseUp {
                point: pt,
                at: self.clock.now(),
            });
        }
        let pending: Vec<PendingMacOsWindow> = {
            let Ok(mut st) = self.state.lock() else {
                return 0;
            };
            std::mem::take(&mut st.deferred_stage0)
                .into_values()
                .collect()
        };
        if pending.is_empty() {
            return 0;
        }
        let count = pending.len();
        if self.driver.schedule_stage0_flush(pending.clone()) {
            return count;
        }
        let mut registered = 0usize;
        for win in pending {
            if self.register_deferred_window_on_worker(win) {
                registered += 1;
            }
        }
        registered
    }

    /// Convenience wrapper flushing Stage-0 deferred windows without a pointer coordinate.
    pub fn on_left_mouse_up(&self) -> usize {
        self.on_left_mouse_up_at(None)
    }

    /// Forwards an off-main hit-tested FFM pointer move into Brain (`C4`, `TDD.md §7.2`).
    pub fn on_pointer_moved(&self, point: Point, hit: PointerHit) {
        (self.event_sink)(PlatformEvent::PointerMoved {
            point,
            hit,
            at: self.clock.now(),
        });
    }

    /// Forwards a non-blocking menu-bar tray user action into Brain (`C3`, `H8`).
    pub fn on_tray_action(&self, action: TrayAction) {
        (self.event_sink)(PlatformEvent::TrayAction {
            action,
            at: self.clock.now(),
        });
    }

    /// Registers a Stage-0 deferred window directly on its owning Per-PID worker thread (`C1`).
    pub fn register_deferred_window_on_worker(&self, pending: PendingMacOsWindow) -> bool {
        self.register_deferred_window_on_worker_if_alive(pending, &|| true)
    }

    /// Variant of [`Self::register_deferred_window_on_worker`] that re-verifies `is_alive()` inside
    /// `lifecycle_emit_lock` + `self.state`.
    pub fn register_deferred_window_on_worker_if_alive(
        &self,
        mut pending: PendingMacOsWindow,
        is_alive: &dyn Fn() -> bool,
    ) -> bool {
        self.register_window_now_if_alive(&mut pending.window, pending.created, is_alive)
    }

    /// Handles `NSWorkspaceDidTerminateApplicationNotification` and kernel `EVFILT_PROC`
    /// (`NOTE_EXIT`): marks worker stopped, cleans up state & `layer_cache`, and emits
    /// `WindowDestroyed` for every surviving handle (`H1`).
    pub fn on_app_terminated(&self, pid: u32) {
        let now = self.clock.now();
        let cancelled_tokens = {
            let Ok(_emit_guard) = self.lifecycle_emit_lock.lock() else {
                return;
            };
            let (worker, handles) = {
                let Ok(mut st) = self.state.lock() else {
                    return;
                };
                st.deferred_stage0.retain(|_, win| win.window.pid != pid);
                st.hidden_pids.remove(&pid);
                st.unhide_breakers.remove(&pid);
                let w = st.workers.remove(&pid);
                let mut owned: Vec<PlatformWindowHandle> = Vec::new();
                st.handle_to_pid.retain(|&h, &mut p| {
                    if p == pid {
                        owned.push(h);
                        false
                    } else {
                        true
                    }
                });
                for handle in &owned {
                    st.lifetimes.remove(handle);
                }
                if let Some(focused) = st.last_known_native_focused
                    && owned.contains(&focused)
                {
                    st.last_known_native_focused = None;
                }
                (w, owned)
            };
            let mut cancelled = Vec::new();
            if let Some(worker) = worker
                && let Ok(mut mb) = worker.mailbox.lock()
            {
                mb.mark_stopped();
                cancelled = mb.drain_cancelled_control_tokens();
            }
            if let Ok(mut cache) = self.layer_cache.lock() {
                for &h in &handles {
                    if let Ok(wid) = u32::try_from(h.0) {
                        cache.on_window_destroyed(wid);
                    }
                }
            }
            for handle in handles {
                (self.event_sink)(PlatformEvent::WindowDestroyed { handle, at: now });
            }
            cancelled
        };
        // Complete any multi-PID `fetch_window_titles_async` gathers waiting on `pid` (`M2`),
        // and fail any other queued per-PID control tokens immediately so Brain never stalls 1.5s (`C5`).
        let completed_gathers = self.fail_title_gathers_for_pid(pid);
        let mut completed_gather_tokens = BTreeSet::new();
        for (token, ordered) in completed_gathers {
            completed_gather_tokens.insert(token);
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Ok(RpcPayload::WindowTitles(ordered)),
                at: now,
            });
        }
        for (token, is_fetch) in cancelled_tokens {
            if completed_gather_tokens.contains(&token) {
                continue;
            }
            let in_multi_gather = is_fetch
                && self
                    .pending_title_gathers
                    .lock()
                    .is_ok_and(|g| g.contains_key(&token));
            if in_multi_gather {
                continue;
            }
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: now,
            });
        }
    }

    fn maybe_unhide_pid(&self, pid: u32, now: SimInstant) -> UnhideOutcome {
        if self.all_stopped.load(Ordering::SeqCst)
            || !self.automatically_unhide.load(Ordering::Acquire)
        {
            return UnhideOutcome::DisabledOrUnmanaged;
        }
        let (outcome, tripped) = {
            let Ok(mut st) = self.state.lock() else {
                return UnhideOutcome::DisabledOrUnmanaged;
            };
            let has_managed = st.handle_to_pid.values().any(|&p| p == pid);
            if !has_managed {
                return UnhideOutcome::DisabledOrUnmanaged;
            }
            let breaker = st.unhide_breakers.entry(pid).or_default();
            breaker.check_and_record(now)
        };
        if tripped {
            eprintln!(
                "WARN: suppressing automatically-unhide-macos-hidden-apps for pid {pid} for 30s after repeated re-hide loop"
            );
        }
        if outcome == UnhideOutcome::Dispatched {
            self.driver.unhide_app_on_main_thread_async(pid);
        }
        outcome
    }

    /// Handles macOS application hide/unhide (`Cmd+H`, `M5`, `C4`, `M1`, `L2`).
    ///
    /// When `is_app_hidden == true` and auto-unhide is active and NOT circuit-breaker suppressed,
    /// triggers `NSRunningApplication::unhide()` and suppresses emitting `is_app_hidden: Some(true)`
    /// so windows remain tiled while macOS unhides them; when auto-unhide is OFF or breaker-tripped,
    /// emits `is_app_hidden: Some(true)` so Brain cleanly parks them into `NativeHiddenApp` (`M1`).
    pub fn on_app_hidden_state_changed(&self, pid: u32, is_app_hidden: bool) {
        let now = self.clock.now();
        let (dispatch_unhide, tripped) = {
            let Ok(_emit_guard) = self.lifecycle_emit_lock.lock() else {
                return;
            };
            let (handles, outcome, tripped) = {
                let Ok(mut st) = self.state.lock() else {
                    return;
                };
                let owned: Vec<PlatformWindowHandle> = st
                    .handle_to_pid
                    .iter()
                    .filter_map(|(&h, &p)| (p == pid).then_some(h))
                    .collect();
                if is_app_hidden {
                    if !owned.is_empty() {
                        st.hidden_pids.insert(pid);
                    }
                } else {
                    st.hidden_pids.remove(&pid);
                }
                if owned.is_empty() {
                    return;
                }
                let (outcome, tripped) = if is_app_hidden
                    && !self.all_stopped.load(Ordering::SeqCst)
                    && self.automatically_unhide.load(Ordering::Acquire)
                {
                    let breaker = st.unhide_breakers.entry(pid).or_default();
                    breaker.check_and_record(now)
                } else {
                    (UnhideOutcome::DisabledOrUnmanaged, false)
                };
                (owned, outcome, tripped)
            };
            let unhide_active = matches!(
                outcome,
                UnhideOutcome::Dispatched | UnhideOutcome::Deduplicated
            );
            if !is_app_hidden || !unhide_active {
                for handle in handles {
                    (self.event_sink)(PlatformEvent::WindowStateChanged {
                        handle,
                        is_native_fullscreen: None,
                        is_minimized: None,
                        is_app_hidden: Some(is_app_hidden),
                        at: now,
                    });
                }
            }
            (outcome == UnhideOutcome::Dispatched, tripped)
        };
        if tripped {
            eprintln!(
                "WARN: suppressing automatically-unhide-macos-hidden-apps for pid {pid} for 30s after repeated re-hide loop"
            );
        }
        if dispatch_unhide {
            self.driver.unhide_app_on_main_thread_async(pid);
        }
    }

    /// Forwards macOS screen-lock / display-sleep notification into Brain Lane 1 (`H1`).
    pub fn on_session_locked(&self) {
        (self.event_sink)(PlatformEvent::SessionLocked {
            at: self.clock.now(),
        });
    }

    /// Forwards macOS screen-unlock / display-wake notification into Brain Lane 1 (`H1`).
    pub fn on_session_unlocked(&self) {
        (self.event_sink)(PlatformEvent::SessionUnlocked {
            at: self.clock.now(),
        });
    }

    /// Forwards an observed live window frame (`kAXWindowMovedNotification` / `Resized`) (`H1`).
    pub fn on_window_geometry_observed(
        &self,
        handle: PlatformWindowHandle,
        rect: Rect,
        left_mouse_down: bool,
    ) {
        if let Ok(wid) = u32::try_from(handle.0)
            && let Some(pid) = self.pid_for_handle(handle)
            && let Some(worker) = self.get_worker(pid)
            && let Ok(mut tabs) = worker.tabs.lock()
        {
            tabs.update_frame(wid, rect);
        }
        (self.event_sink)(PlatformEvent::WindowGeometryObserved {
            handle,
            rect,
            left_mouse_down,
            at: self.clock.now(),
        });
    }

    /// Forwards a live window title update (`kAXTitleChangedNotification`) (`H1`).
    pub fn on_window_title_changed(&self, handle: PlatformWindowHandle, title: String) {
        (self.event_sink)(PlatformEvent::WindowTitleChanged {
            handle,
            title,
            at: self.clock.now(),
        });
    }

    /// Forwards native fullscreen / minimized / hidden-app state transitions (`H1`).
    pub fn on_window_state_changed(
        &self,
        handle: PlatformWindowHandle,
        is_native_fullscreen: Option<bool>,
        is_minimized: Option<bool>,
    ) {
        if let Some(minimized) = is_minimized
            && let Ok(mut st) = self.state.lock()
        {
            if minimized && st.manager_minimized.contains(&handle) {
                return;
            }
            if !minimized {
                st.manager_minimized.remove(&handle);
            }
        }
        (self.event_sink)(PlatformEvent::WindowStateChanged {
            handle,
            is_native_fullscreen,
            is_minimized,
            is_app_hidden: None,
            at: self.clock.now(),
        });
    }

    fn lookup_window_layer_unlocked(&self, cg_wid: u32, now: SimInstant) -> Option<i32> {
        let probe = self
            .layer_cache
            .lock()
            .ok()
            .map(|c| c.lookup_if_fresh(cg_wid, now, false))?;
        match probe {
            LayerCacheProbe::Hit(layer) => layer,
            LayerCacheProbe::NeedsRefresh { clear_negatives } => {
                let snapshot = self.driver.cg_window_layer_snapshot();
                self.layer_cache
                    .lock()
                    .ok()
                    .and_then(|mut c| c.apply_snapshot(cg_wid, now, clear_negatives, snapshot))
            }
        }
    }

    fn classify_window_for_registration(
        &self,
        win: &mut DiscoveredMacOsWindow,
        now: SimInstant,
    ) -> Option<WindowCreationInfo> {
        let cg_wid = win.snapshot.cg_window_id;
        let needs_layer = win
            .snapshot
            .bundle_id
            .as_deref()
            .and_then(KnownBundleId::from_bundle_id)
            .is_some_and(KnownBundleId::uses_window_level_popup_filter);
        if needs_layer && win.snapshot.window_level.is_none() {
            let layer = self.lookup_window_layer_unlocked(cg_wid, now);
            win.snapshot.window_level = layer.map(MacosWindowLevel::from_cg_layer);
        }

        let policy = MacosHiddenAppPolicy::from_config_flag(
            self.automatically_unhide.load(Ordering::Acquire),
        );
        let classification =
            classify_macos_window_full(&win.snapshot, win.app_is_hidden, policy).ok()?;
        if matches!(
            classification.base_decision,
            WindowDecision::Ignore | WindowDecision::Popup
        ) {
            return None;
        }

        let handle = PlatformWindowHandle(u64::from(cg_wid));
        let process_start_time = self.driver.process_start_time_us(win.pid).unwrap_or(0);
        Some(WindowCreationInfo {
            handle,
            pid: win.pid,
            process_start_time,
            app_id: win.app_id.clone(),
            app_name: win.app_name.clone(),
            title: win.title.clone(),
            frame: win.frame,
            is_rule_float: false,
            is_floating_default: matches!(classification.base_decision, WindowDecision::Float),
            is_native_fullscreen: matches!(
                classification.native_state,
                MacosNativeWindowState::NativeFullscreen
            ),
            is_minimized: matches!(
                classification.native_state,
                MacosNativeWindowState::NativeMinimized
            ),
            is_app_hidden: false,
            is_xwayland: false,
        })
    }

    fn register_window_now_if_alive(
        &self,
        win: &mut DiscoveredMacOsWindow,
        created: bool,
        is_alive: &dyn Fn() -> bool,
    ) -> bool {
        let now = self.clock.now();
        let Some(info) = self.classify_window_for_registration(win, now) else {
            return false;
        };
        let handle = info.handle;
        let already_special = info.is_native_fullscreen || info.is_minimized;
        let (hidden_outcome, hidden_tripped) = {
            let Ok(_emit_guard) = self.lifecycle_emit_lock.lock() else {
                return false;
            };
            let mut info = info;
            let (worker, lifetime, launch, hidden_outcome, hidden_tripped, emit_app_hidden) = {
                let Ok(mut st) = self.state.lock() else {
                    return false;
                };
                if !is_alive() {
                    return false;
                }
                // Enumeration and AXWindowCreated can discover the same live window.
                let fresh = st.handle_to_pid.insert(handle, win.pid) != Some(win.pid);
                if fresh {
                    st.lifetimes.remove(&handle);
                }
                let lifetime = st.lifetimes.entry(handle).or_default().clone();
                if win.app_is_hidden {
                    st.hidden_pids.insert(win.pid);
                }
                let launch = created && fresh && !st.hidden_pids.contains(&win.pid);
                let (hidden_outcome, hidden_tripped) = if win.app_is_hidden {
                    if self.all_stopped.load(Ordering::SeqCst)
                        || !self.automatically_unhide.load(Ordering::Acquire)
                    {
                        (UnhideOutcome::DisabledOrUnmanaged, false)
                    } else {
                        let breaker = st.unhide_breakers.entry(win.pid).or_default();
                        breaker.check_and_record(now)
                    }
                } else {
                    (UnhideOutcome::DisabledOrUnmanaged, false)
                };
                let unhide_active = matches!(
                    hidden_outcome,
                    UnhideOutcome::Dispatched | UnhideOutcome::Deduplicated
                );
                let emit_app_hidden = win.app_is_hidden && !already_special && !unhide_active;
                info.is_app_hidden = emit_app_hidden;
                let w = st
                    .workers
                    .entry(win.pid)
                    .or_insert_with(|| Arc::new(PidWorker::new(self.cfg.experimental_native_tabs)));
                (
                    Arc::clone(w),
                    lifetime,
                    launch,
                    hidden_outcome,
                    hidden_tripped,
                    emit_app_hidden,
                )
            };
            if let Ok(mut wins) = worker.windows.lock() {
                wins.insert(handle);
            }
            if let Some(fp) = win.tab_fingerprint.clone()
                && let Ok(mut tabs) = worker.tabs.lock()
            {
                tabs.track_window(ObservedTabWindow {
                    cg_window_id: win.snapshot.cg_window_id,
                    fingerprint: fp,
                    title: win.title.clone(),
                    frame: Some(win.frame),
                });
            }
            let info = Box::new(info);
            let at = now;
            (self.event_sink)(if launch {
                PlatformEvent::MacWindowCreated { info, lifetime, at }
            } else {
                PlatformEvent::MacWindowDiscovered { info, lifetime, at }
            });
            if emit_app_hidden {
                (self.event_sink)(PlatformEvent::WindowStateChanged {
                    handle,
                    is_native_fullscreen: None,
                    is_minimized: None,
                    is_app_hidden: Some(true),
                    at: now,
                });
            }
            (hidden_outcome, hidden_tripped)
        };
        // Keep AX IPC strictly outside `lifecycle_emit_lock`.
        self.driver.ax_subscribe_window(win.pid, handle);
        if hidden_tripped {
            eprintln!(
                "WARN: suppressing automatically-unhide-macos-hidden-apps for pid {} for 30s after repeated re-hide loop",
                win.pid
            );
        }
        if hidden_outcome == UnhideOutcome::Dispatched {
            self.driver.unhide_app_on_main_thread_async(win.pid);
        }
        true
    }

    /// Handles window destruction: cancels any Stage-0 deferred ghost window (`H4`), evicts
    /// `CGWindowLayer` cache, clears mailbox ordering & focus cache (`M2`), and emits
    /// `PlatformEvent::WindowDestroyed`.
    pub fn on_window_destroyed(&self, pid: u32, handle: PlatformWindowHandle) {
        let now = self.clock.now();
        let wid_u32 = u32::try_from(handle.0).ok();
        let (was_only_deferred, worker) = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            let removed_deferred =
                wid_u32.is_some_and(|wid| st.deferred_stage0.remove(&wid).is_some());
            st.manager_minimized.remove(&handle);
            let was_registered = st.handle_to_pid.remove(&handle).is_some();
            st.lifetimes.remove(&handle);
            if st.last_known_native_focused == Some(handle) {
                st.last_known_native_focused = None;
            }
            let w = st.workers.get(&pid).cloned();
            (removed_deferred && !was_registered, w)
        };
        if let Some(wid) = wid_u32
            && let Ok(mut cache) = self.layer_cache.lock()
        {
            cache.on_window_destroyed(wid);
        }
        if was_only_deferred {
            // Transient tab-dragged window destroyed before mouse-up: never registered, so do NOT
            // emit a stray `WindowDestroyed` or leave a ghost in `deferred_stage0` (`H4`).
            return;
        }
        if let Some(worker) = worker {
            if let Ok(mut wins) = worker.windows.lock() {
                wins.remove(&handle);
            }
            if let Ok(mut mb) = worker.mailbox.lock() {
                mb.forget_handle(handle);
            }
            if let Some(wid) = wid_u32
                && let Ok(mut tabs) = worker.tabs.lock()
            {
                tabs.remove_window(wid);
            }
        }
        self.driver.ax_unsubscribe_window(pid, handle);
        (self.event_sink)(PlatformEvent::WindowDestroyed { handle, at: now });
    }

    /// Handles uncoalesced `kAXMainWindowChangedNotification` for `experimental-native-tabs` (`H5`).
    ///
    /// Performs pure diff & mailbox remap under short-lived per-PID locks, then runs AX
    /// unsubscribe/subscribe and `event_sink` strictly outside all locks (`H3`, `M2`).
    pub fn on_main_window_changed(&self, pid: u32, curr_windows: &[ObservedTabWindow]) -> bool {
        self.on_main_window_changed_with_active(pid, curr_windows, None)
    }

    /// Corroborated `kAXMainWindowChangedNotification` handler (`M2`, `H5`).
    pub fn on_main_window_changed_with_active(
        &self,
        pid: u32,
        curr_windows: &[ObservedTabWindow],
        active_main_wid: Option<u32>,
    ) -> bool {
        let now = self.clock.now();
        let Some(worker) = self.get_worker(pid) else {
            return false;
        };
        let outcome = {
            let Ok(mut tabs) = worker.tabs.lock() else {
                return false;
            };
            let Ok(mut mb) = worker.mailbox.lock() else {
                return false;
            };
            tabs.reconcile_main_window_changed_corroborated(
                curr_windows,
                active_main_wid,
                &mut mb,
                |_| {},
                |_| {},
            )
        };
        let Some(remap) = outcome else {
            return false;
        };

        {
            let Ok(_emit_guard) = self.lifecycle_emit_lock.lock() else {
                return false;
            };
            {
                let Ok(mut st) = self.state.lock() else {
                    return false;
                };
                if !st
                    .workers
                    .get(&pid)
                    .is_some_and(|w| Arc::ptr_eq(w, &worker))
                    || st.handle_to_pid.get(&remap.old_handle) != Some(&pid)
                {
                    return false;
                }
                st.manager_minimized.remove(&remap.old_handle);
                st.handle_to_pid.remove(&remap.old_handle);
                st.handle_to_pid.insert(remap.new_handle, pid);
                if let Some(lifetime) = st.lifetimes.remove(&remap.old_handle) {
                    st.lifetimes.insert(remap.new_handle, lifetime);
                }
                if st.last_known_native_focused == Some(remap.old_handle) {
                    st.last_known_native_focused = Some(remap.new_handle);
                }
            }
            if let Ok(mut wins) = worker.windows.lock() {
                wins.remove(&remap.old_handle);
                wins.insert(remap.new_handle);
            }

            (self.event_sink)(PlatformEvent::WindowHandleRemapped {
                old_handle: remap.old_handle,
                new_handle: remap.new_handle,
            });
            (self.event_sink)(PlatformEvent::WindowTitleChanged {
                handle: remap.new_handle,
                title: remap.new_title,
                at: now,
            });
            // Emit `ApplyOutcome::HandleRemapped` so Brain's `GeometryEchoFsm` clears any in-flight
            // `Applying`/`Settling` state cleanly (preserving `Hidden`/`Clamped`, `H2`, `H5`).
            let _ = remap.interrupted_in_flight_set_frame;
            (self.event_sink)(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::HandleRemapped {
                    old_handle: remap.old_handle,
                    new_handle: remap.new_handle,
                },
                at: now,
            });
        }

        // AX observers bind per `AXUIElementRef`: unsubscribe old and subscribe new strictly
        // outside all locks (`H3`, `H5`).
        self.driver.ax_unsubscribe_window(pid, remap.old_handle);
        self.driver.ax_subscribe_window(pid, remap.new_handle);
        true
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn on_carbon_repeat(
        &self,
        spec: &CarbonHotkeySpec,
        permit: aero_platform::backend::RepeatPermit,
    ) {
        if spec.repeatable && spec.keymap_gen == self.current_keymap_gen.load(Ordering::SeqCst) {
            (self.event_sink)(PlatformEvent::HotkeyRepeat {
                binding_id: spec.binding_id,
                mode: spec.mode.clone(),
                registration: spec.registration,
                permit,
                at: self.clock.now(),
            });
        }
    }

    /// Handles Carbon hotkey callback, dropping stale callbacks from superseded modes via `keymap_gen` (`H7`).
    pub fn on_carbon_hotkey_fired(&self, spec: &CarbonHotkeySpec) -> bool {
        if spec.keymap_gen != self.current_keymap_gen.load(Ordering::SeqCst) {
            return false;
        }
        (self.event_sink)(PlatformEvent::MacHotkeyPressed {
            binding_id: spec.binding_id,
            mode: spec.mode.clone(),
            registration: spec.registration,
            at: self.clock.now(),
        });
        true
    }

    /// Handles OS native focus observation (including `Cmd+Tab` onto a parked window, `H7`).
    ///
    /// Change-gates duplicate observations against `last_known_native_focused` and forwards into
    /// Brain so Brain owns workspace switches and WAL pruning (`AGENTS.md §1.2`).
    pub fn on_native_focus_changed(
        &self,
        handle: Option<PlatformWindowHandle>,
        explicit_user_click: bool,
    ) -> bool {
        self.driver.on_ax_focused_window_changed();
        if let Ok(mut st) = self.state.lock() {
            if !explicit_user_click && st.last_known_native_focused == handle {
                return false;
            }
            st.last_known_native_focused = handle;
        }
        (self.event_sink)(PlatformEvent::WindowFocused {
            handle,
            explicit_user_click,
            at: self.clock.now(),
        });
        true
    }

    /// Handles display reconfiguration (`didChangeScreenParametersNotification`), advancing
    /// `current_topology_epoch = max(current, max_seen_plan_epoch) + 1` (`H3`, `M1`).
    pub fn on_display_reconfigured(&self, raw_displays: &[RawMacOsDisplay]) -> u64 {
        let monitors = normalize_macos_monitors(raw_displays);
        let new_epoch = {
            let Ok(mut st) = self.state.lock() else {
                return 0;
            };
            st.monitors.clone_from(&monitors);
            let cur = self.current_topology_epoch.load(Ordering::SeqCst);
            let max_seen = self.max_seen_plan_epoch.load(Ordering::SeqCst);
            let next = cur.max(max_seen).saturating_add(1);
            self.current_topology_epoch.store(next, Ordering::SeqCst);
            next
        };
        if let Ok(mut cache) = self.layer_cache.lock() {
            cache.invalidate_all();
        }
        (self.event_sink)(PlatformEvent::MonitorTopologyChanged {
            monitors,
            epoch: new_epoch,
        });
        new_epoch
    }

    /// Restores `AXEnhancedUserInterface` for a single PID (invoked on that PID's own `CFRunLoop`
    /// worker thread by the 100 ms idle timer or clean shutdown teardown, `H1`, `H3`).
    ///
    /// Returns `Some(next_delay)` when EUI still requires restoration (either remaining time in the
    /// 100 ms idle window or `1 s` backoff on `PendingRestore`) so the worker re-arms its timer (`H3`).
    pub fn sweep_pid_eui_restore(&self, pid: u32, force: bool) -> Option<Duration> {
        let now = self.clock.now();
        let worker = self.get_worker(pid)?;
        let mut eui = worker.eui.lock().ok()?;
        if !eui.needs_restore() {
            return None;
        }
        let mut ax_ops = DriverPidAxOps {
            driver: self.driver.as_ref(),
            pid,
        };
        let _ = eui.maybe_restore(&mut ax_ops, now, force);
        match eui.state() {
            EuiState::Idle => None,
            EuiState::DisabledForBatch { last_op_at } => {
                let elapsed = now.saturating_duration_since_us(last_op_at);
                let rem_us = EUI_IDLE_RESTORE_US.saturating_sub(elapsed).max(1_000);
                Some(Duration::from_micros(rem_us))
            }
            EuiState::PendingRestore => Some(Duration::from_secs(1)),
        }
    }

    /// Runs periodic idle EUI restoration across all tracked Per-PID workers (`TDD.md §7.3.3`, `H6`).
    pub fn sweep_idle_eui_restores(&self, force: bool) {
        let now = self.clock.now();
        let workers: Vec<(u32, Arc<PidWorker>)> = self
            .state
            .lock()
            .map(|st| {
                st.workers
                    .iter()
                    .map(|(&pid, w)| (pid, Arc::clone(w)))
                    .collect()
            })
            .unwrap_or_default();
        for (pid, worker) in workers {
            if let Ok(mut eui) = worker.eui.lock()
                && eui.needs_restore()
            {
                let mut ax_ops = DriverPidAxOps {
                    driver: self.driver.as_ref(),
                    pid,
                };
                let _ = eui.maybe_restore(&mut ax_ops, now, force);
            }
        }
    }

    /// Returns the current EUI restore state for `pid` (inspection helper for tests & telemetry).
    #[must_use]
    pub fn pid_eui_needs_restore(&self, pid: u32) -> bool {
        self.get_worker(pid)
            .and_then(|w| w.eui.lock().ok().map(|eui| eui.needs_restore()))
            .unwrap_or(false)
    }

    fn wake_pid_worker(&self, pid: u32) -> bool {
        if self.all_stopped.load(Ordering::SeqCst) {
            return false;
        }
        match self.driver.schedule_pid_drain(pid) {
            PidDrainSchedule::RunInline => {
                self.drain_pid_worker(pid);
                true
            }
            PidDrainSchedule::AsyncScheduled => true,
            PidDrainSchedule::DroppedUnavailable => false,
        }
    }

    fn wake_pid_worker_or_fail_token(&self, pid: u32, worker: &PidWorker, token: CommandToken) {
        if !self.wake_pid_worker(pid) {
            let removed = worker
                .mailbox
                .lock()
                .is_ok_and(|mut mb| mb.remove_control_by_token(token));
            if removed {
                (self.event_sink)(PlatformEvent::RpcResult {
                    token,
                    result: Err(PlatformError::WindowGone),
                    at: self.clock.now(),
                });
            }
        }
    }

    /// Drains all queued mailbox batches for `pid` on the owning Per-PID worker thread (`H1`).
    pub fn drain_pid_worker(&self, pid: u32) {
        if self.all_stopped.load(Ordering::SeqCst) {
            return;
        }
        let Some(worker) = self.get_worker(pid) else {
            return;
        };
        let batch = {
            let Ok(mut mb) = worker.mailbox.lock() else {
                return;
            };
            if mb.is_stopped() {
                return;
            }
            mb.drain_batch()
        };
        if batch.is_empty() {
            return;
        }

        // 1. Restores & Closes first (`H4`, `M5`).
        for entries in batch.restores {
            let _ = self.restore_all_windows_blocking(&entries, Duration::from_secs(1));
        }
        for (token, handle, quit_if_last) in batch.closes {
            self.exec_pid_close(pid, token, handle, quit_if_last);
        }

        // 2. Bucket 1 (Show/Move) + Bucket 2 (Hide) under per-PID batch-scoped EUI guard!
        let has_geo_ops = !batch.show_and_move.is_empty() || !batch.hides.is_empty();
        if has_geo_ops {
            self.begin_pid_eui(pid, &worker, self.clock.now());
        }

        for op in batch.show_and_move {
            let current_epoch = self.current_topology_epoch.load(Ordering::SeqCst);
            if op.topology_epoch < current_epoch {
                (self.event_sink)(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::DroppedStaleEpoch {
                        handle: op.handle,
                        tx_gen: op.tx_gen,
                    },
                    at: self.clock.now(),
                });
                continue;
            }
            self.max_seen_plan_epoch
                .fetch_max(op.topology_epoch, Ordering::SeqCst);
            let exec = self.exec_pid_show_move(pid, &worker, &op);
            if let AxGeometryExecOutcome::Apply(outcome) = exec {
                (self.event_sink)(PlatformEvent::ApplyOutcome {
                    outcome,
                    at: self.clock.now(),
                });
            }
        }

        // 3. Coalesced Focus strictly AFTER same-PID Bucket 1 unhide/move and BEFORE Bucket 2 hides (`H4`, `H7`).
        if !self.all_stopped.load(Ordering::SeqCst)
            && let Some(focus) = batch.focus
        {
            self.exec_pid_focus(pid, focus);
        }

        // 4. Native window state mutations (`AXFullScreen` / `AXMinimized`) strictly AFTER show/focus
        //    so chained `focus; macos-native-fullscreen on` unhides/raises first (`C5`).
        for (token, handle, op) in batch.native_states {
            self.exec_pid_native_state(pid, token, handle, op);
        }

        // 5. Bucket 2 (Hide) — corner park under the same per-PID batch EUI guard (`H6`).
        // Re-check `all_stopped` before every hide so shutdown restore is NEVER raced (`H1`).
        for hide in batch.hides {
            if self.all_stopped.load(Ordering::SeqCst) {
                break;
            }
            let current_epoch = self.current_topology_epoch.load(Ordering::SeqCst);
            if hide.topology_epoch < current_epoch {
                (self.event_sink)(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::DroppedStaleEpoch {
                        handle: hide.handle,
                        tx_gen: hide.tx_gen,
                    },
                    at: self.clock.now(),
                });
                continue;
            }
            self.max_seen_plan_epoch
                .fetch_max(hide.topology_epoch, Ordering::SeqCst);
            let exec = self.exec_pid_hide(pid, &worker, &hide);
            if hide.resize_park.is_some() && !matches!(exec, AxGeometryExecOutcome::Apply(_)) {
                eprintln!(
                    "macOS built-in park unresolved for {:?}, retaining recovery record: {exec:?}",
                    hide.handle
                );
            }
            if let AxGeometryExecOutcome::Apply(outcome) = exec {
                (self.event_sink)(PlatformEvent::ApplyOutcome {
                    outcome,
                    at: self.clock.now(),
                });
            }
        }

        // 5. Non-geometry queries (`FetchTitles`, `DumpDebug`).
        for query in batch.queries {
            self.exec_pid_query(pid, query);
        }

        // 6. Arm per-PID 100 ms idle EUI restoration timer whenever EUI is disabled (`H1`).
        if worker.eui.lock().is_ok_and(|eui| eui.needs_restore()) {
            self.driver.arm_pid_eui_restore_timer(pid);
        }
    }

    fn begin_pid_eui(&self, pid: u32, worker: &PidWorker, now: SimInstant) {
        if let Ok(mut eui) = worker.eui.lock() {
            let mut ax_ops = DriverPidAxOps {
                driver: self.driver.as_ref(),
                pid,
            };
            eui.begin_frame_batch(&mut ax_ops, now);
        }
    }

    fn exec_pid_show_move(
        &self,
        pid: u32,
        worker: &PidWorker,
        op: &WindowShowMoveOp,
    ) -> AxGeometryExecOutcome {
        let now = self.clock.now();
        if self
            .state
            .lock()
            .is_ok_and(|st| st.manager_minimized.contains(&op.handle))
        {
            if !self.driver.manager_minimize(pid, op.handle, false) {
                return AxGeometryExecOutcome::TransientFailure;
            }
            if let Ok(mut st) = self.state.lock() {
                st.manager_minimized.remove(&op.handle);
            }
        }
        let wid_u32 = u32::try_from(op.handle.0).ok();
        if let Some(wid) = wid_u32
            && let Ok(mut tabs) = worker.tabs.lock()
        {
            tabs.set_in_flight_set_frame(wid, true);
        }
        let res = if let Ok(mut eui) = worker.eui.lock() {
            let mut ax_ops = DriverPidAxOps {
                driver: self.driver.as_ref(),
                pid,
            };
            eui.apply_size_pos_size(&mut ax_ops, op.handle, op.tx_gen, op.target_rect, now)
        } else {
            AxGeometryExecOutcome::TransientFailure
        };
        if let Some(wid) = wid_u32
            && let Ok(mut tabs) = worker.tabs.lock()
        {
            tabs.set_in_flight_set_frame(wid, false);
            if let AxGeometryExecOutcome::Apply(
                ApplyOutcome::Applied { observed_rect, .. }
                | ApplyOutcome::Clamped { observed_rect, .. },
            ) = &res
            {
                tabs.update_frame(wid, *observed_rect);
            }
        }
        if op.unhide
            && std::env::var("AEROGRID_EXPERIMENTAL_MINIMIZE").as_deref() == Ok("1")
            && self.driver.minimized(pid, op.handle) != Some(false)
        {
            return AxGeometryExecOutcome::TransientFailure;
        }
        res
    }

    fn minimize_owned_tile(
        &self,
        pid: u32,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        current: impl Fn() -> bool,
    ) -> AxGeometryExecOutcome {
        let owned = self
            .state
            .lock()
            .is_ok_and(|st| st.manager_minimized.contains(&handle));
        if owned && self.driver.minimized(pid, handle) != Some(true) {
            return AxGeometryExecOutcome::TransientFailure;
        }
        if !owned {
            if !self.driver.manager_minimize(pid, handle, true) {
                return AxGeometryExecOutcome::TransientFailure;
            }
            let Ok(mut st) = self.state.lock() else {
                return AxGeometryExecOutcome::TransientFailure;
            };
            if st.handle_to_pid.get(&handle) != Some(&pid) {
                return AxGeometryExecOutcome::TransientFailure;
            }
            st.manager_minimized.insert(handle);
        }
        if !current() {
            return AxGeometryExecOutcome::TransientFailure;
        }
        AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden { handle, tx_gen })
    }

    fn corner_readback(hide: &WindowHideOp, frame: Option<Rect>) -> ApplyOutcome {
        let handle = hide.handle;
        let tx_gen = hide.tx_gen;
        let restore = hide.restore_rect;
        let Some(r) = frame.filter(|r| {
            Some(Point::new(r.x, r.y)) == hide.park_position
                && r.width > 0
                && r.height > 0
                && r.width <= restore.width
                && r.height <= restore.height
        }) else {
            return ApplyOutcome::ParkUnconfirmed { handle, tx_gen };
        };
        if r.width == restore.width && r.height == restore.height {
            ApplyOutcome::Hidden { handle, tx_gen }
        } else {
            ApplyOutcome::ParkSizeChanged {
                handle,
                tx_gen,
                observed_rect: r,
            }
        }
    }

    fn exec_pid_hide(
        &self,
        pid: u32,
        worker: &PidWorker,
        hide: &WindowHideOp,
    ) -> AxGeometryExecOutcome {
        let handle = hide.handle;
        let tx_gen = hide.tx_gen;
        let current = || {
            hide.resize_park.is_none_or(|park| {
                park.pid == pid
                    && park.process_start_time != 0
                    && self.driver.process_start_time_us(pid) == Some(park.process_start_time)
            }) && hide.corner_attempt.as_ref().is_none_or(|attempt| {
                attempt.pid == pid
                    && attempt.process_start_time != 0
                    && self.driver.process_start_time_us(pid) == Some(attempt.process_start_time)
            }) && !self.all_stopped.load(Ordering::SeqCst)
                && self.current_topology_epoch.load(Ordering::SeqCst) <= hide.topology_epoch
                && self.state.lock().is_ok_and(|st| {
                    st.handle_to_pid.get(&handle) == Some(&pid)
                        && hide.corner_attempt.as_ref().is_none_or(|attempt| {
                            st.lifetimes.get(&handle) == Some(&attempt.lifetime)
                        })
                })
                && worker
                    .mailbox
                    .lock()
                    .is_ok_and(|mb| mb.hide_is_current(hide))
        };
        if !current() {
            return AxGeometryExecOutcome::TransientFailure;
        }
        if hide.method == aero_platform::HideMethod::MacMinimizePending {
            return self.minimize_owned_tile(pid, handle, tx_gen, current);
        }
        let screens = self.current_monitors();

        let now = self.clock.now();
        let Ok(mut eui) = worker.eui.lock() else {
            return AxGeometryExecOutcome::TransientFailure;
        };
        let mut ax_ops = DriverPidAxOps {
            driver: self.driver.as_ref(),
            pid,
        };
        let Some(park_pos) = hide.park_position else {
            return AxGeometryExecOutcome::TransientFailure;
        };
        if let Some(park) = hide.resize_park {
            let size = park.size;
            let target = Rect::new(park_pos.x, park_pos.y, size.width, size.height);
            if self.plan_resized_park(&screens, hide.restore_rect, "") != Some(target)
                || self.driver.minimized(pid, handle) != Some(false)
                || !current()
            {
                return AxGeometryExecOutcome::TransientFailure;
            }
            return eui.resize_and_park(&mut ax_ops, hide, target, now, current);
        }
        let right_edge = screens.iter().map(|m| m.rect.right()).max();
        let exterior_right = screens.len() > 1 && right_edge == park_pos.x.checked_add(1);
        if !exterior_right {
            if !current() {
                return AxGeometryExecOutcome::TransientFailure;
            }
            if screens.len() > 1
                && !hide
                    .corner_attempt
                    .as_ref()
                    .is_some_and(|a| a.write.claim())
            {
                return AxGeometryExecOutcome::Apply(ApplyOutcome::ParkUnconfirmed {
                    handle,
                    tx_gen,
                });
            }
            let outcome = eui.apply_corner_hide(&mut ax_ops, handle, tx_gen, park_pos, now);
            if screens.len() <= 1 {
                return outcome;
            }
            if !current() {
                return AxGeometryExecOutcome::TransientFailure;
            }
            if !matches!(
                outcome,
                AxGeometryExecOutcome::Apply(ApplyOutcome::Hidden { .. })
            ) {
                return outcome;
            }
            // AX can accept a move without performing it. Away from the far
            // right, even a width increase can expose a visible window.
            let read = ax_ops.get_window_frame(handle);
            if !current() {
                return AxGeometryExecOutcome::TransientFailure;
            }
            return AxGeometryExecOutcome::Apply(Self::corner_readback(hide, read.value.ok()));
        }
        let outcome = eui.park_across_screens(&mut ax_ops, handle, tx_gen, park_pos, now, current);
        if !matches!(outcome, AxGeometryExecOutcome::Apply(_)) {
            eprintln!("macOS cross-display park unconfirmed for {handle:?}: {outcome:?}");
        }
        outcome
    }

    fn exec_pid_close(
        &self,
        pid: u32,
        token: CommandToken,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
    ) {
        let res = self.driver.ax_close_window(pid, handle, quit_if_last);
        let rpc_res = match res.value {
            Ok(closed) => Ok(RpcPayload::CloseDispatched { closed }),
            Err(code) => Err(ax_code_to_platform_error(code, res.elapsed_us)),
        };
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: rpc_res,
            at: self.clock.now(),
        });
    }

    fn exec_pid_native_state(
        &self,
        pid: u32,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) {
        if self.all_stopped.load(Ordering::SeqCst) {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.clock.now(),
            });
            return;
        }
        let res = self.driver.ax_set_native_window_state(pid, handle, op);
        let rpc_res = match res.value {
            Ok((changed, active)) => Ok(RpcPayload::NativeWindowStateApplied { changed, active }),
            Err(code) => Err(ax_code_to_platform_error(code, res.elapsed_us)),
        };
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: rpc_res,
            at: self.clock.now(),
        });
    }

    fn exec_pid_focus(&self, pid: u32, focus: FocusOp) {
        let Some(handle) = focus.target else {
            return;
        };
        // Check 1: drop stale focus BEFORE worker AXMain+AXRaise (`H7`).
        if focus.focus_gen != self.latest_focus_gen.load(Ordering::SeqCst) {
            return;
        }
        let ax_res = self.driver.ax_raise_and_make_main(pid, handle);
        match ax_res.disposition() {
            AxErrorDisposition::Ok => {}
            AxErrorDisposition::WindowGone => {
                (self.event_sink)(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::WindowGone { handle, tx_gen: 0 },
                    at: self.clock.now(),
                });
                return;
            }
            AxErrorDisposition::HungTimeout
            | AxErrorDisposition::TransientError
            | AxErrorDisposition::Unsupported => {
                // Never activate app or emit `FocusApplied` when AXRaise/AXMain failed (`M2`)!
                return;
            }
        }
        // Check 2: drop stale focus BEFORE queuing Main-Thread `activateWithOptions` (`H7`).
        if focus.focus_gen != self.latest_focus_gen.load(Ordering::SeqCst) {
            return;
        }
        let latest_ref = Arc::clone(&self.latest_focus_gen);
        let latest_for_done = Arc::clone(&self.latest_focus_gen);
        let state_for_done = Arc::clone(&self.state);
        let focus_gen = focus.focus_gen;
        let sink = Arc::clone(&self.event_sink);
        let clock = Arc::clone(&self.clock);
        // Check 3: driver evaluates `still_current()` on Main Queue right before `activateWithOptions`
        // and delivers completion asynchronously via `on_done` (zero `exec_sync`, `C3`, `H7`).
        self.driver.activate_app_on_main_thread_async(
            pid,
            focus_gen,
            Box::new(move || latest_ref.load(Ordering::SeqCst) == focus_gen),
            Box::new(move |activated| {
                if activated {
                    // Sync `last_known_native_focused` iff still current & alive (prevents dropping
                    // subsequent `Cmd+Tab` onto a previously parked window, `H3`), dropping lock
                    // strictly BEFORE invoking `sink(...)`!
                    if let Ok(mut st) = state_for_done.lock()
                        && latest_for_done.load(Ordering::SeqCst) == focus_gen
                        && st.handle_to_pid.contains_key(&handle)
                    {
                        st.last_known_native_focused = Some(handle);
                    }
                    sink(PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::FocusApplied {
                            focus_gen,
                            target: Some(handle),
                        },
                        at: clock.now(),
                    });
                }
            }),
        );
    }

    fn exec_pid_query(&self, pid: u32, query: WorkerControlOp) {
        match query {
            WorkerControlOp::FetchTitles { token, handles } => {
                let mut entries = Vec::with_capacity(handles.len());
                for h in handles {
                    let title = self
                        .driver
                        .ax_fetch_window_title(pid, h)
                        .value
                        .ok()
                        .flatten();
                    entries.push((h, title));
                }
                let final_results = self.complete_title_gather_slice(token, pid, entries);
                if let Some(ordered) = final_results {
                    (self.event_sink)(PlatformEvent::RpcResult {
                        token,
                        result: Ok(RpcPayload::WindowTitles(ordered)),
                        at: self.clock.now(),
                    });
                }
            }
            WorkerControlOp::DumpDebug { token, handle } => {
                let res = self.driver.ax_dump_window_debug_info(pid, handle);
                let payload = match res.value {
                    Ok(info) => Ok(RpcPayload::WindowDebugInfo(info)),
                    Err(code) => Err(ax_code_to_platform_error(code, res.elapsed_us)),
                };
                (self.event_sink)(PlatformEvent::RpcResult {
                    token,
                    result: payload,
                    at: self.clock.now(),
                });
            }
            WorkerControlOp::Close { .. }
            | WorkerControlOp::SetNativeState { .. }
            | WorkerControlOp::RestoreBatch { .. } => {}
        }
    }

    fn complete_title_gather_slice(
        &self,
        token: CommandToken,
        pid: u32,
        slice: Vec<(PlatformWindowHandle, Option<String>)>,
    ) -> Option<Vec<(PlatformWindowHandle, Option<String>)>> {
        let Ok(mut gathers) = self.pending_title_gathers.lock() else {
            return Some(slice);
        };
        let Some(state) = gathers.get_mut(&token) else {
            return Some(slice);
        };
        for (h, title) in slice {
            state.collected.insert(h, title);
        }
        state.pending_pids.remove(&pid);
        if !state.pending_pids.is_empty() {
            return None;
        }
        let finished = gathers.remove(&token)?;
        let ordered = finished
            .ordered_handles
            .into_iter()
            .map(|h| {
                let t = finished.collected.get(&h).cloned().flatten();
                (h, t)
            })
            .collect();
        Some(ordered)
    }

    fn fail_title_gathers_for_pid(&self, pid: u32) -> Vec<CompletedTitleGather> {
        let Ok(mut gathers) = self.pending_title_gathers.lock() else {
            return Vec::new();
        };
        let mut ready_tokens = Vec::new();
        for (&token, state) in gathers.iter_mut() {
            if state.pending_pids.remove(&pid) && state.pending_pids.is_empty() {
                ready_tokens.push(token);
            }
        }
        let mut completed = Vec::with_capacity(ready_tokens.len());
        for token in ready_tokens {
            if let Some(finished) = gathers.remove(&token) {
                let ordered = finished
                    .ordered_handles
                    .into_iter()
                    .map(|h| {
                        let t = finished.collected.get(&h).cloned().flatten();
                        (h, t)
                    })
                    .collect();
                completed.push((token, ordered));
            }
        }
        completed
    }

    fn pid_for_handle(&self, handle: PlatformWindowHandle) -> Option<u32> {
        self.state
            .lock()
            .ok()
            .and_then(|st| st.handle_to_pid.get(&handle).copied())
    }
}

impl<D: MacOsSystemDriver> PlatformBackend for MacOsEngine<D> {
    fn capabilities(&self) -> BackendCapabilities {
        Self::macos_capabilities()
    }

    fn plan_resized_park(
        &self,
        screens: &[MonitorInfo],
        restore: Rect,
        app_id: &str,
    ) -> Option<Rect> {
        if app_id == crate::corner::ZOOM_BUNDLE_ID {
            return None;
        }
        crate::corner::resized_park(
            screens,
            self.resize_park_display.load(Ordering::SeqCst),
            restore,
            self.parking_inset,
        )
    }

    fn plan_corner_park_position(
        &self,
        monitor: &MonitorInfo,
        all_monitors: &[MonitorInfo],
        window_size: Size,
        app_id: &str,
        park_shrank: bool,
    ) -> Option<Point> {
        Some(plan_with_inset(
            monitor,
            all_monitors,
            window_size,
            app_id,
            self.parking_inset,
            park_shrank,
        ))
    }

    fn dispatch_show_and_move(&self, _plan_id: u64, ops: Vec<WindowShowMoveOp>) {
        let mut touched_pids = BTreeSet::new();
        let mut gone_events = Vec::new();
        let mut routed: Vec<(u32, Arc<PidWorker>, WindowShowMoveOp)> =
            Vec::with_capacity(ops.len());
        {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            for op in ops {
                let Some(&pid) = st.handle_to_pid.get(&op.handle) else {
                    gone_events.push((op.handle, op.tx_gen));
                    continue;
                };
                let worker = Arc::clone(st.workers.entry(pid).or_insert_with(|| {
                    Arc::new(PidWorker::new(self.cfg.experimental_native_tabs))
                }));
                routed.push((pid, worker, op));
            }
        }
        // Emit `WindowGone` strictly outside `self.state` lock (`H3`).
        for (handle, tx_gen) in gone_events {
            (self.event_sink)(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::WindowGone { handle, tx_gen },
                at: self.clock.now(),
            });
        }
        for (pid, worker, op) in routed {
            if worker
                .mailbox
                .lock()
                .is_ok_and(|mut mb| mb.push_show_move(op))
            {
                touched_pids.insert(pid);
            }
        }
        for pid in touched_pids {
            self.wake_pid_worker(pid);
        }
    }

    fn dispatch_hide_and_focus(
        &self,
        _plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    ) {
        let mut touched_pids = BTreeSet::new();
        let mut gone_events = Vec::new();
        let mut routed_focus: Option<(u32, Arc<PidWorker>, FocusOp)> = None;
        let mut routed_hides: Vec<(u32, Arc<PidWorker>, WindowHideOp)> =
            Vec::with_capacity(hides.len());

        if let Some(ref f) = focus {
            // Strictly monotonic focus generation (`M2`).
            self.latest_focus_gen
                .fetch_max(f.focus_gen, Ordering::SeqCst);
            // Empty-workspace desktop focus: keep `last_known_native_focused` untouched (change-gating)
            // and immediately emit `FocusApplied { target: None }` so `FocusEchoFsm` never stalls 1.2s (`H7`)!
            if f.target.is_none() {
                (self.event_sink)(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::FocusApplied {
                        focus_gen: f.focus_gen,
                        target: None,
                    },
                    at: self.clock.now(),
                });
            }
        }

        {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            if let Some(f) = focus
                && let Some(target_h) = f.target
            {
                if let Some(&pid) = st.handle_to_pid.get(&target_h) {
                    let worker = Arc::clone(st.workers.entry(pid).or_insert_with(|| {
                        Arc::new(PidWorker::new(self.cfg.experimental_native_tabs))
                    }));
                    routed_focus = Some((pid, worker, f));
                } else {
                    gone_events.push((target_h, 0));
                }
            }

            for hide in hides {
                let Some(&pid) = st.handle_to_pid.get(&hide.handle) else {
                    gone_events.push((hide.handle, hide.tx_gen));
                    continue;
                };
                let worker = Arc::clone(st.workers.entry(pid).or_insert_with(|| {
                    Arc::new(PidWorker::new(self.cfg.experimental_native_tabs))
                }));
                routed_hides.push((pid, worker, hide));
            }
        }

        // Emit `WindowGone` strictly outside `self.state` lock (`H3`).
        for (handle, tx_gen) in gone_events {
            (self.event_sink)(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::WindowGone { handle, tx_gen },
                at: self.clock.now(),
            });
        }
        if let Some((pid, worker, f)) = routed_focus
            && worker.mailbox.lock().is_ok_and(|mut mb| mb.push_focus(f))
        {
            touched_pids.insert(pid);
        }
        for (pid, worker, hide) in routed_hides {
            if worker.mailbox.lock().is_ok_and(|mut mb| mb.push_hide(hide)) {
                touched_pids.insert(pid);
            }
        }

        for pid in touched_pids {
            self.wake_pid_worker(pid);
        }
    }

    fn dispatch_warp_pointer(&self, _plan_id: u64, point: Point) {
        self.driver.warp_pointer(point);
    }

    fn set_active_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
    ) {
        let keymap_gen = self.current_keymap_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let mut specs = compile_carbon_keymap(&keymap, keymap_gen);
        for spec in &mut specs {
            spec.registration = Some(token);
        }
        let macos_ver = self.driver.macos_version();
        let mode_owned = mode.to_owned();
        let sink = Arc::clone(&self.event_sink);
        let clock = Arc::clone(&self.clock);
        self.driver.replace_carbon_hotkeys_async(
            specs,
            Box::new(move |failed| {
                let warnings: Vec<String> = failed
                    .into_iter()
                    .map(|(spec, status)| {
                        format_register_hotkey_error(
                            &spec.raw_notation,
                            spec.modifiers,
                            status,
                            macos_ver,
                        )
                    })
                    .collect();
                sink(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::BindingsApplied {
                        mode: mode_owned,
                        warnings,
                    }),
                    at: clock.now(),
                });
            }),
        );
    }

    fn request_full_refresh(&self, epoch: u64) {
        if let Ok(mut cache) = self.layer_cache.lock() {
            cache.invalidate_all();
        }
        let _ = self.driver.request_full_refresh_async(epoch);
        (self.event_sink)(PlatformEvent::FullRefreshRequested { epoch });
    }

    fn close_window_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
    ) {
        let Some(pid) = self.pid_for_handle(handle) else {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.clock.now(),
            });
            return;
        };
        let Some(worker) = self.get_or_create_worker(pid) else {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.clock.now(),
            });
            return;
        };
        let push_res = worker
            .mailbox
            .lock()
            .map_or(Err(PushControlError::Stopped), |mut mb| {
                mb.push_control(WorkerControlOp::Close {
                    token,
                    handle,
                    quit_if_last,
                })
            });
        if let Err(err) = push_res {
            let plat_err = match err {
                PushControlError::Stopped => PlatformError::WindowGone,
                PushControlError::Full => PlatformError::Timeout,
            };
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(plat_err),
                at: self.clock.now(),
            });
            return;
        }
        self.wake_pid_worker_or_fail_token(pid, &worker, token);
    }

    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>) {
        if handles.is_empty() {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Ok(RpcPayload::WindowTitles(Vec::new())),
                at: self.clock.now(),
            });
            return;
        }

        // Fan out title reads strictly to each owning PID's worker mailbox (zero Brain-thread AX, `C1`).
        let mut by_pid: BTreeMap<u32, Vec<PlatformWindowHandle>> = BTreeMap::new();
        for &h in &handles {
            if let Some(pid) = self.pid_for_handle(h) {
                by_pid.entry(pid).or_default().push(h);
            }
        }
        if by_pid.is_empty() {
            let empty = handles.into_iter().map(|h| (h, None)).collect();
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Ok(RpcPayload::WindowTitles(empty)),
                at: self.clock.now(),
            });
            return;
        }

        // Fast path: 1 PID and all handles known -> direct mailbox reply without gather table.
        if by_pid.len() == 1
            && by_pid
                .values()
                .next()
                .is_some_and(|v| v.len() == handles.len())
            && let Some((&pid, _)) = by_pid.iter().next()
            && let Some(worker) = self.get_or_create_worker(pid)
        {
            let push_res = worker
                .mailbox
                .lock()
                .map_or(Err(PushControlError::Stopped), |mut mb| {
                    mb.push_control(WorkerControlOp::FetchTitles { token, handles })
                });
            if let Err(err) = push_res {
                let plat_err = match err {
                    PushControlError::Stopped => PlatformError::WindowGone,
                    PushControlError::Full => PlatformError::Timeout,
                };
                (self.event_sink)(PlatformEvent::RpcResult {
                    token,
                    result: Err(plat_err),
                    at: self.clock.now(),
                });
                return;
            }
            self.wake_pid_worker_or_fail_token(pid, &worker, token);
            return;
        }

        // Multi-PID (or partially unknown) fan-out/gather strictly across Per-PID workers (`C1`, `M2`, `H2`).
        let pid_list: Vec<(u32, Vec<PlatformWindowHandle>)> = by_pid.into_iter().collect();
        let pending_pids: BTreeSet<u32> = pid_list.iter().map(|(pid, _)| *pid).collect();
        if let Ok(mut gathers) = self.pending_title_gathers.lock() {
            gathers.insert(
                token,
                TitleGatherState {
                    ordered_handles: handles,
                    collected: BTreeMap::new(),
                    pending_pids,
                },
            );
        }
        for (pid, pid_handles) in pid_list {
            let pushed_worker = self.get_or_create_worker(pid).filter(|worker| {
                worker.mailbox.lock().is_ok_and(|mut mb| {
                    mb.push_control(WorkerControlOp::FetchTitles {
                        token,
                        handles: pid_handles,
                    })
                    .is_ok()
                })
            });
            let dispatched = if let Some(worker) = pushed_worker {
                if self.wake_pid_worker(pid) {
                    true
                } else {
                    let _ = worker
                        .mailbox
                        .lock()
                        .map(|mut mb| mb.remove_control_by_token(token));
                    false
                }
            } else {
                false
            };
            if !dispatched
                && let Some(ordered) = self.complete_title_gather_slice(token, pid, Vec::new())
            {
                (self.event_sink)(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::WindowTitles(ordered)),
                    at: self.clock.now(),
                });
            }
        }
    }

    fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle) {
        let Some(pid) = self.pid_for_handle(handle) else {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.clock.now(),
            });
            return;
        };
        let Some(worker) = self.get_or_create_worker(pid) else {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.clock.now(),
            });
            return;
        };
        let push_res = worker
            .mailbox
            .lock()
            .map_or(Err(PushControlError::Stopped), |mut mb| {
                mb.push_control(WorkerControlOp::DumpDebug { token, handle })
            });
        if let Err(err) = push_res {
            let plat_err = match err {
                PushControlError::Stopped => PlatformError::WindowGone,
                PushControlError::Full => PlatformError::Timeout,
            };
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(plat_err),
                at: self.clock.now(),
            });
            return;
        }
        self.wake_pid_worker_or_fail_token(pid, &worker, token);
    }

    fn query_pointer_position_async(&self, token: CommandToken) {
        let sink = Arc::clone(&self.event_sink);
        let clock = Arc::clone(&self.clock);
        self.driver
            .query_pointer_position_async(Box::new(move |res| {
                sink(PlatformEvent::RpcResult {
                    token,
                    result: res.map(RpcPayload::PointerPosition),
                    at: clock.now(),
                });
            }));
    }

    fn adjust_volume_async(&self, token: CommandToken, op: VolumeOp) {
        let sink = Arc::clone(&self.event_sink);
        let clock = Arc::clone(&self.clock);
        self.driver.adjust_volume_async(
            op,
            Box::new(move |res| {
                sink(PlatformEvent::RpcResult {
                    token,
                    result: res
                        .map(|(percent, muted)| RpcPayload::VolumeAdjusted { percent, muted }),
                    at: clock.now(),
                });
            }),
        );
    }

    fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
        let sink = Arc::clone(&self.event_sink);
        let clock = Arc::clone(&self.clock);
        self.driver.set_login_item_async(
            enabled,
            Box::new(move |res| {
                sink(PlatformEvent::RpcResult {
                    token,
                    result: res.map(|enabled| RpcPayload::LoginItemUpdated { enabled }),
                    at: clock.now(),
                });
            }),
        );
    }

    fn set_native_window_state_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) {
        if self.all_stopped.load(Ordering::SeqCst) {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.clock.now(),
            });
            return;
        }
        let Some(pid) = self.pid_for_handle(handle) else {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.clock.now(),
            });
            return;
        };
        let Some(worker) = self.get_or_create_worker(pid) else {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.clock.now(),
            });
            return;
        };
        let push_res = worker
            .mailbox
            .lock()
            .map_or(Err(PushControlError::Stopped), |mut mb| {
                mb.push_control(WorkerControlOp::SetNativeState { token, handle, op })
            });
        if let Err(err) = push_res {
            let plat_err = match err {
                PushControlError::Stopped => PlatformError::WindowGone,
                PushControlError::Full => PlatformError::Timeout,
            };
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(plat_err),
                at: self.clock.now(),
            });
            return;
        }
        self.wake_pid_worker_or_fail_token(pid, &worker, token);
    }

    fn on_runtime_config_changed(&self, cfg: RuntimeBackendConfig) {
        self.driver
            .on_focus_follows_mouse_changed(cfg.focus_follows_mouse);
        let prev = self
            .automatically_unhide
            .swap(cfg.automatically_unhide_macos_hidden_apps, Ordering::AcqRel);
        if !prev && cfg.automatically_unhide_macos_hidden_apps {
            let now = self.clock.now();
            let hidden_pids: Vec<u32> = self
                .state
                .lock()
                .map(|st| st.hidden_pids.iter().copied().collect())
                .unwrap_or_default();
            for pid in hidden_pids {
                let _ = self.maybe_unhide_pid(pid, now);
            }
        }
    }

    fn update_tray_state(&self, state: TrayMenuState) {
        self.driver.update_tray_state(state);
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        timeout: Duration,
    ) -> RestoreSummary {
        let deadline = Instant::now() + timeout;
        let monitors = self.recovery_monitors();

        if let Some(summary) = self
            .driver
            .restore_windows_blocking_override(entries, &monitors, timeout)
        {
            return summary;
        }

        // Group entries by PID so EUI toggles ONCE per PID and `PendingRestore` stays persisted
        // inside the owning `PidWorker`'s `EuiSessionState` (`M1`).
        let mut by_pid: BTreeMap<u32, Vec<&RecoveryEntry>> = BTreeMap::new();
        for entry in entries {
            by_pid.entry(entry.pid).or_default().push(entry);
        }

        let mut summary = RestoreSummary::default();
        let mut deadline_exceeded = false;

        for (pid, pid_entries) in by_pid {
            let live_start = self.driver.process_start_time_us(pid);
            if live_start.is_none() || monitors.is_empty() || deadline_exceeded {
                summary.failed += pid_entries.len();
                continue;
            }

            let Some(worker) = self.get_or_create_worker(pid) else {
                summary.failed += pid_entries.len();
                continue;
            };
            let mut eui_started = false;
            let mut ax_ops = DriverPidAxOps {
                driver: self.driver.as_ref(),
                pid,
            };

            for (idx, entry) in pid_entries.iter().enumerate() {
                // Verify anti-PID-recycling start time STRICTLY BEFORE any AX IPC (`M1`).
                if entry.process_start_time == 0 {
                    summary.failed += 1;
                    continue;
                }
                if live_start != Some(entry.process_start_time) {
                    continue;
                }
                if Instant::now() >= deadline {
                    deadline_exceeded = true;
                    summary.failed += pid_entries.len() - idx;
                    break;
                }

                let frame_res = self.driver.ax_get_window_frame(pid, entry.handle);
                let Ok(live_frame) = frame_res.value else {
                    summary.failed += 1;
                    continue;
                };

                if let MacOsRecoveryDecision::RestoreTo(target_rect) =
                    decide_macos_recovery_action(entry, live_start, live_frame, &monitors)
                {
                    let now = self.clock.now();
                    let restored = if let Ok(mut eui) = worker.eui.lock() {
                        if !eui_started {
                            eui.begin_frame_batch(&mut ax_ops, now);
                            eui_started = true;
                        }
                        if crate::recovery::is_fitted_restore(entry, live_frame, target_rect) {
                            let current = || {
                                Instant::now() < deadline
                                    && self.driver.process_start_time_us(pid) == live_start
                            };
                            crate::recovery::FittedRestore::position(
                                &mut ax_ops,
                                entry,
                                live_frame,
                                target_rect,
                                current,
                            )
                            .is_some_and(|pending| pending.expand(&mut ax_ops, current))
                        } else {
                            let exec = eui.apply_size_pos_size(
                                &mut ax_ops,
                                entry.handle,
                                0,
                                target_rect,
                                now,
                            );
                            crate::recovery::verified_restore(&exec, entry, live_start, &monitors)
                        }
                    } else {
                        false
                    };
                    if restored {
                        summary.restored += 1;
                    } else {
                        summary.failed += 1;
                    }
                }
            }

            if eui_started && let Ok(mut eui) = worker.eui.lock() {
                let _ = eui.maybe_restore(&mut ax_ops, self.clock.now(), true);
            }
        }

        self.sweep_idle_eui_restores(true);
        summary
    }
}

fn ax_code_to_platform_error(code: AxErrorCode, elapsed_us: u64) -> PlatformError {
    match classify_ax_error(code, elapsed_us) {
        AxErrorDisposition::WindowGone => PlatformError::WindowGone,
        AxErrorDisposition::HungTimeout => PlatformError::Timeout,
        AxErrorDisposition::Ok | AxErrorDisposition::TransientError => {
            PlatformError::OsError(format!("AX error {code:?}"))
        }
        AxErrorDisposition::Unsupported => {
            PlatformError::CapabilityUnsupported("AX attribute unsupported".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use aero_classify::macos::{AxAttr, AxButtonState, MacosActivationPolicy};
    use aero_platform::{
        CompiledBinding, HideMethod, KeyModifiers, LogicalKey, PhysicalKey, SimClock,
    };

    use super::*;
    use crate::corner::{AppKitRect, ZOOM_BUNDLE_ID};

    struct SimMacOsDriver {
        refuse_position: AtomicBool,
        position_writes: AtomicU64,
        on_frame_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        fail_frame_read: AtomicBool,
        left_mouse_down: AtomicBool,
        layers: Mutex<Vec<(u32, i32)>>,
        frames: Mutex<BTreeMap<PlatformWindowHandle, Rect>>,
        eui: Mutex<BTreeMap<u32, bool>>,
        activations: Mutex<Vec<(u32, u64)>>,
        hotkey_failures: Mutex<Vec<(u32, i32)>>,
        carbon_specs: Mutex<Vec<CarbonHotkeySpec>>,
        start_times: Mutex<BTreeMap<u32, u64>>,
        fail_eui_restore_once: AtomicBool,
        drain_mode: Mutex<PidDrainSchedule>,
        scheduled_drains: Mutex<Vec<u32>>,
        armed_eui_timers: Mutex<Vec<u32>>,
        capture_stage0_flush: AtomicBool,
        captured_stage0_windows: Mutex<Vec<PendingMacOsWindow>>,
        restore_override: Mutex<Option<RestoreSummary>>,
        native_fullscreen: Mutex<BTreeMap<PlatformWindowHandle, bool>>,
        native_minimized: Mutex<BTreeMap<PlatformWindowHandle, bool>>,
        unhid_pids: Mutex<Vec<u32>>,
    }

    impl SimMacOsDriver {
        fn new() -> Self {
            Self {
                refuse_position: AtomicBool::new(false),
                position_writes: AtomicU64::new(0),
                on_frame_read: Mutex::new(None),
                fail_frame_read: AtomicBool::new(false),
                left_mouse_down: AtomicBool::new(false),
                layers: Mutex::new(Vec::new()),
                frames: Mutex::new(BTreeMap::new()),
                eui: Mutex::new(BTreeMap::new()),
                activations: Mutex::new(Vec::new()),
                hotkey_failures: Mutex::new(Vec::new()),
                carbon_specs: Mutex::new(Vec::new()),
                start_times: Mutex::new(BTreeMap::new()),
                fail_eui_restore_once: AtomicBool::new(false),
                drain_mode: Mutex::new(PidDrainSchedule::RunInline),
                scheduled_drains: Mutex::new(Vec::new()),
                armed_eui_timers: Mutex::new(Vec::new()),
                capture_stage0_flush: AtomicBool::new(false),
                captured_stage0_windows: Mutex::new(Vec::new()),
                restore_override: Mutex::new(None),
                native_fullscreen: Mutex::new(BTreeMap::new()),
                native_minimized: Mutex::new(BTreeMap::new()),
                unhid_pids: Mutex::new(Vec::new()),
            }
        }
    }

    impl MacOsSystemDriver for SimMacOsDriver {
        fn is_left_mouse_button_down(&self) -> bool {
            self.left_mouse_down.load(Ordering::SeqCst)
        }

        fn cg_window_layer_snapshot(&self) -> Vec<(u32, i32)> {
            self.layers.lock().map(|g| g.clone()).unwrap_or_default()
        }

        fn macos_version(&self) -> Option<(u32, u32)> {
            Some((15, 1))
        }

        fn replace_carbon_hotkeys(
            &self,
            specs: &[CarbonHotkeySpec],
        ) -> Vec<(CarbonHotkeySpec, i32)> {
            *self
                .carbon_specs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = specs.to_vec();
            let fails = self
                .hotkey_failures
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            specs
                .iter()
                .filter_map(|s| {
                    fails
                        .iter()
                        .find(|(id, _)| *id == s.binding_id)
                        .map(|(_, status)| (s.clone(), *status))
                })
                .collect()
        }

        fn ax_get_enhanced_user_interface(&self, pid: u32) -> AxCallResult<bool> {
            let val = self
                .eui
                .lock()
                .ok()
                .and_then(|g| g.get(&pid).copied())
                .unwrap_or(false);
            AxCallResult::ok(val, 100)
        }

        fn ax_set_enhanced_user_interface(&self, pid: u32, enabled: bool) -> AxCallResult<()> {
            if enabled && self.fail_eui_restore_once.swap(false, Ordering::SeqCst) {
                return AxCallResult::err(AxErrorCode::CannotComplete, 1_000_000);
            }
            if let Ok(mut g) = self.eui.lock() {
                g.insert(pid, enabled);
            }
            AxCallResult::ok((), 100)
        }

        fn ax_set_window_size(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
            size: Size,
        ) -> AxCallResult<()> {
            if let Ok(mut g) = self.frames.lock() {
                let entry = g.entry(handle).or_default();
                entry.width = size.width;
                entry.height = size.height;
            }
            AxCallResult::ok((), 100)
        }

        fn ax_set_window_position(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
            origin: Point,
        ) -> AxCallResult<()> {
            self.position_writes.fetch_add(1, Ordering::SeqCst);
            if self.refuse_position.load(Ordering::SeqCst) {
                return AxCallResult::ok((), 100);
            }
            if let Ok(mut g) = self.frames.lock() {
                let entry = g.entry(handle).or_default();
                entry.x = origin.x;
                entry.y = origin.y;
            }
            AxCallResult::ok((), 100)
        }

        fn ax_get_window_frame(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
        ) -> AxCallResult<Rect> {
            if let Some(action) = self.on_frame_read.lock().ok().and_then(|mut g| g.take()) {
                action();
            }
            if self.fail_frame_read.load(Ordering::SeqCst) {
                return AxCallResult::err(AxErrorCode::CannotComplete, 100);
            }
            let maybe = self
                .frames
                .lock()
                .ok()
                .and_then(|g| g.get(&handle).copied());
            match maybe {
                Some(r) => AxCallResult::ok(r, 100),
                None => AxCallResult::err(AxErrorCode::InvalidUIElement, 100),
            }
        }

        fn ax_raise_and_make_main(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
        ) -> AxCallResult<()> {
            let exists = self.frames.lock().is_ok_and(|g| g.contains_key(&handle));
            if exists {
                AxCallResult::ok((), 100)
            } else {
                AxCallResult::err(AxErrorCode::InvalidUIElement, 100)
            }
        }

        fn ax_close_window(
            &self,
            _pid: u32,
            _handle: PlatformWindowHandle,
            _quit_if_last: bool,
        ) -> AxCallResult<bool> {
            AxCallResult::ok(true, 100)
        }

        fn ax_fetch_window_title(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
        ) -> AxCallResult<Option<String>> {
            AxCallResult::ok(Some(format!("Title-{}", handle.0)), 100)
        }

        fn ax_dump_window_debug_info(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
        ) -> AxCallResult<String> {
            AxCallResult::ok(format!("cg_window_id: {}", handle.0), 100)
        }

        fn ax_set_native_window_state(
            &self,
            _pid: u32,
            handle: PlatformWindowHandle,
            op: NativeWindowStateOp,
        ) -> AxCallResult<(bool, bool)> {
            match op {
                NativeWindowStateOp::SetFullscreen(desired) => {
                    let Ok(mut g) = self.native_fullscreen.lock() else {
                        return AxCallResult::err(AxErrorCode::Failure(-25200), 100);
                    };
                    let cur = g.get(&handle).copied().unwrap_or(false);
                    let target = desired.unwrap_or(!cur);
                    let changed = target != cur;
                    g.insert(handle, target);
                    AxCallResult::ok((changed, target), 100)
                }
                NativeWindowStateOp::Minimize => {
                    let Ok(mut g) = self.native_minimized.lock() else {
                        return AxCallResult::err(AxErrorCode::Failure(-25200), 100);
                    };
                    let cur = g.get(&handle).copied().unwrap_or(false);
                    let changed = !cur;
                    g.insert(handle, true);
                    AxCallResult::ok((changed, true), 100)
                }
            }
        }

        fn unhide_app_on_main_thread_async(&self, pid: u32) {
            if let Ok(mut g) = self.unhid_pids.lock() {
                g.push(pid);
            }
        }

        fn ax_unsubscribe_window(&self, _pid: u32, _handle: PlatformWindowHandle) {}
        fn ax_subscribe_window(&self, _pid: u32, _handle: PlatformWindowHandle) {}

        fn activate_app_on_main_thread(
            &self,
            pid: u32,
            focus_gen: u64,
            still_current: Box<dyn FnOnce() -> bool + Send>,
        ) -> bool {
            if !still_current() {
                return false;
            }
            if let Ok(mut g) = self.activations.lock() {
                g.push((pid, focus_gen));
            }
            true
        }

        fn warp_pointer(&self, _point: Point) {}
        fn query_pointer_position(&self) -> Result<Point, PlatformError> {
            Ok(Point::new(500, 500))
        }
        fn adjust_volume(
            &self,
            _op: VolumeOp,
        ) -> Result<(Option<u8>, Option<bool>), PlatformError> {
            Ok((Some(65), Some(false)))
        }
        fn set_login_item(&self, enabled: bool) -> Result<bool, PlatformError> {
            Ok(enabled)
        }
        fn minimized(&self, _pid: u32, _handle: PlatformWindowHandle) -> Option<bool> {
            Some(false)
        }
        fn process_start_time_us(&self, pid: u32) -> Option<u64> {
            self.start_times
                .lock()
                .ok()
                .and_then(|g| g.get(&pid).copied())
        }

        fn schedule_pid_drain(&self, pid: u32) -> PidDrainSchedule {
            let mode = self
                .drain_mode
                .lock()
                .map_or(PidDrainSchedule::RunInline, |g| *g);
            if mode == PidDrainSchedule::AsyncScheduled
                && let Ok(mut g) = self.scheduled_drains.lock()
            {
                g.push(pid);
            }
            mode
        }

        fn arm_pid_eui_restore_timer(&self, pid: u32) {
            if let Ok(mut g) = self.armed_eui_timers.lock() {
                g.push(pid);
            }
        }

        fn schedule_stage0_flush(&self, windows: Vec<PendingMacOsWindow>) -> bool {
            if !self.capture_stage0_flush.load(Ordering::SeqCst) {
                return false;
            }
            if let Ok(mut g) = self.captured_stage0_windows.lock() {
                g.extend(windows);
            }
            true
        }

        fn restore_windows_blocking_override(
            &self,
            _entries: &[RecoveryEntry],
            _monitors: &[MacOsRecoveryMonitor],
            _timeout: Duration,
        ) -> Option<RestoreSummary> {
            self.restore_override.lock().ok().and_then(|g| *g)
        }
    }

    fn standard_snapshot(cg_wid: u32, bundle_id: &str) -> MacosAxSnapshot {
        MacosAxSnapshot {
            cg_window_id: cg_wid,
            bundle_id: Some(bundle_id.to_owned()),
            activation_policy: MacosActivationPolicy::Regular,
            window_level: None,
            subrole: AxAttr::Present("AXStandardWindow".to_owned()),
            title: AxAttr::Present("Doc".to_owned()),
            identifier: AxAttr::Missing,
            is_fullscreen: AxAttr::Present(false),
            is_minimized: AxAttr::Present(false),
            close_button: AxButtonState::Present {
                enabled: AxAttr::Present(true),
            },
            fullscreen_button: AxButtonState::Present {
                enabled: AxAttr::Present(true),
            },
            zoom_button: AxButtonState::Present {
                enabled: AxAttr::Present(true),
            },
            minimize_button: AxButtonState::Present {
                enabled: AxAttr::Present(true),
            },
            ..MacosAxSnapshot::default()
        }
    }

    struct TestEngineHarness {
        driver: Arc<SimMacOsDriver>,
        clock: Arc<SimClock>,
        events: Arc<Mutex<Vec<PlatformEvent>>>,
        initial_monitors: Vec<MonitorInfo>,
        engine: MacOsEngine<SimMacOsDriver>,
    }

    fn setup_test_engine() -> TestEngineHarness {
        let driver = Arc::new(SimMacOsDriver::new());
        let clock = Arc::new(SimClock::new(1_000));
        let events: Arc<Mutex<Vec<PlatformEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_sink_ref = Arc::clone(&events);

        let initial_monitors = normalize_macos_monitors(&[RawMacOsDisplay {
            cg_display_id: 1,
            name: "Built-in".to_owned(),
            appkit_frame: AppKitRect::new(0.0, 0.0, 1920.0, 1080.0),
            appkit_visible_frame: AppKitRect::new(0.0, 0.0, 1920.0, 1055.0),
            backing_scale_factor: 2.0,
        }]);
        let engine = MacOsEngine::new(
            Arc::clone(&driver),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(move |ev| {
                if let Ok(mut g) = ev_sink_ref.lock() {
                    g.push(ev);
                }
            }),
            MacOsEngineConfig {
                self_pid: 9999,
                experimental_native_tabs: true,
                hidden_app_policy: MacosHiddenAppPolicy::ParkHiddenApps,
                initial_monitors: initial_monitors.clone(),
            },
        );
        TestEngineHarness {
            driver,
            clock,
            events,
            initial_monitors,
            engine,
        }
    }

    fn discover_park_fixture(engine: &MacOsEngine<SimMacOsDriver>, frame: Rect) {
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 810,
            app_id: "fixture".into(),
            app_name: "Fixture".into(),
            title: "Test".into(),
            frame,
            app_is_hidden: false,
            snapshot: standard_snapshot(8100, "fixture"),
            tab_fingerprint: None,
        }));
    }

    fn three_screen_hide(
        engine: &MacOsEngine<SimMacOsDriver>,
        driver: &SimMacOsDriver,
    ) -> Result<WindowHideOp, &'static str> {
        let epoch = engine.on_display_reconfigured(&[1, 2, 3].map(|id| {
            let rect = AppKitRect::new(f64::from(id - 1) * 1920., 0., 1920., 1080.);
            RawMacOsDisplay {
                cg_display_id: id,
                name: id.to_string(),
                appkit_frame: rect,
                appkit_visible_frame: rect,
                backing_scale_factor: 2.,
            }
        }));
        let screens = engine.current_monitors();
        let point = engine.plan_corner_park_position(
            &screens[0],
            &screens,
            Size::new(800, 600),
            "fixture",
            false,
        );
        assert_eq!(point, Some(Point::new(-799, 1079)));
        let handle = PlatformWindowHandle(8100);
        let visible = Rect::new(50, 40, 800, 600);
        driver
            .start_times
            .lock()
            .map_err(|_| "starts")?
            .insert(810, 42);
        driver.layers.lock().map_err(|_| "layers")?.push((8100, 0));
        discover_park_fixture(engine, visible);
        *driver.drain_mode.lock().map_err(|_| "mode")? = PidDrainSchedule::AsyncScheduled;
        Ok(WindowHideOp {
            handle,
            tx_gen: 1,
            topology_epoch: epoch,
            method: HideMethod::CornerPark,
            park_position: point,
            corner_attempt: Some(aero_platform::backend::CornerAttempt {
                pid: 810,
                process_start_time: 42,
                lifetime: engine.state.lock().map_err(|_| "state")?.lifetimes[&handle].clone(),
                write: aero_platform::backend::OneShotPermit::default(),
            }),
            resize_park: None,
            restore_rect: visible,
        })
    }

    #[test]
    fn non_exterior_park_requires_current_exact_readback() -> Result<(), &'static str> {
        let TestEngineHarness {
            engine,
            driver,
            events,
            ..
        } = setup_test_engine();
        let engine = Arc::new(engine);
        let hide = three_screen_hide(&engine, &driver)?;
        let handle = hide.handle;
        let visible = hide.restore_rect;
        let parked = Rect::new(-799, 1079, 800, 600);
        let run = |tx_gen, frame, refuse, fail| -> Result<_, &'static str> {
            driver
                .frames
                .lock()
                .map_err(|_| "frames")?
                .insert(handle, frame);
            driver.refuse_position.store(refuse, Ordering::SeqCst);
            driver.fail_frame_read.store(fail, Ordering::SeqCst);
            events.lock().map_err(|_| "events")?.clear();
            let mut op = hide.clone();
            op.tx_gen = tx_gen;
            op.corner_attempt.as_mut().ok_or("attempt")?.write =
                aero_platform::backend::OneShotPermit::default();
            engine.dispatch_hide_and_focus(tx_gen, vec![op], None);
            engine.drain_pid_worker(810);
            assert_eq!(driver.position_writes.swap(0, Ordering::SeqCst), 1);
            let actual = driver.frames.lock().map_err(|_| "frames")?[&handle];
            let outcomes = events
                .lock()
                .map_err(|_| "events")?
                .iter()
                .filter_map(|event| match event {
                    PlatformEvent::ApplyOutcome { outcome, .. } => Some(outcome.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            Ok((actual, outcomes))
        };
        let unconfirmed = |tx_gen| vec![ApplyOutcome::ParkUnconfirmed { handle, tx_gen }];
        // A duplicate AXWindowCreated after enumeration is still the same window.
        discover_park_fixture(&engine, visible);
        assert_eq!(run(1, visible, true, false)?, (visible, unconfirmed(1)));
        assert_eq!(run(2, visible, false, true)?, (parked, unconfirmed(2)));
        for (generation, frame) in (3..).zip([
            Rect::new(-799, 1078, 700, 600),
            Rect::new(-798, 1079, 800, 600),
            Rect::new(-799, 1079, 0, 600),
            Rect::new(-799, 1079, 850, 600),
        ]) {
            assert_eq!(
                run(generation, frame, true, false)?,
                (frame, unconfirmed(generation))
            );
        }
        assert_eq!(
            run(7, visible, false, false)?,
            (parked, vec![ApplyOutcome::Hidden { handle, tx_gen: 7 }])
        );
        let smaller = Rect::new(-799, 1079, 700, 600);
        assert_eq!(
            run(8, smaller, false, false)?,
            (
                smaller,
                vec![ApplyOutcome::ParkSizeChanged {
                    handle,
                    tx_gen: 8,
                    observed_rect: smaller
                }]
            )
        );

        let next = Arc::clone(&engine);
        *driver.on_frame_read.lock().map_err(|_| "hook")? = Some(Box::new(move || {
            next.dispatch_show_and_move(
                10,
                vec![WindowShowMoveOp {
                    handle,
                    tx_gen: 10,
                    topology_epoch: hide.topology_epoch,
                    unhide: true,
                    target_rect: visible,
                    is_floating: false,
                    is_native_fullscreen: false,
                    cross_dpi_move: false,
                }],
            );
        }));
        assert_eq!(run(9, smaller, false, false)?, (smaller, vec![]));
        engine.drain_pid_worker(810);
        assert_eq!(
            driver.frames.lock().map_err(|_| "frames")?[&handle],
            visible
        );
        Ok(())
    }

    #[test]
    fn non_exterior_park_carry_during_refusal_cannot_move_visible_window()
    -> Result<(), &'static str> {
        let TestEngineHarness {
            engine,
            driver,
            events,
            ..
        } = setup_test_engine();
        let engine = Arc::new(engine);
        let hide = three_screen_hide(&engine, &driver)?;
        let handle = hide.handle;
        let visible = hide.restore_rect;
        driver
            .frames
            .lock()
            .map_err(|_| "frames")?
            .insert(handle, visible);
        driver.refuse_position.store(true, Ordering::SeqCst);
        let next = Arc::clone(&engine);
        let carry = WindowHideOp {
            tx_gen: 2,
            ..hide.clone()
        };
        *driver.on_frame_read.lock().map_err(|_| "hook")? = Some(Box::new(move || {
            next.dispatch_hide_and_focus(2, vec![carry], None);
        }));
        events.lock().map_err(|_| "events")?.clear();
        engine.dispatch_hide_and_focus(1, vec![hide], None);
        engine.drain_pid_worker(810);
        driver.refuse_position.store(false, Ordering::SeqCst);
        engine.drain_pid_worker(810);
        assert_eq!(
            driver.frames.lock().map_err(|_| "frames")?[&handle],
            visible
        );
        assert_eq!(driver.position_writes.load(Ordering::SeqCst), 1);
        assert!(matches!(
            events.lock().map_err(|_| "events")?.as_slice(),
            [PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::ParkUnconfirmed { tx_gen: 2, .. },
                ..
            }]
        ));
        Ok(())
    }

    #[test]
    fn non_exterior_park_rejects_replacement_owner() -> Result<(), &'static str> {
        let TestEngineHarness { engine, driver, .. } = setup_test_engine();
        let mut hide = three_screen_hide(&engine, &driver)?;
        for (pid, start) in [(811, 42), (810, 43)] {
            hide.tx_gen += 1;
            let attempt = hide.corner_attempt.as_mut().ok_or("missing attempt")?;
            attempt.pid = pid;
            attempt.process_start_time = start;
            engine.dispatch_hide_and_focus(hide.tx_gen, vec![hide.clone()], None);
            engine.drain_pid_worker(810);
            assert_eq!(driver.position_writes.load(Ordering::SeqCst), 0);
        }
        let attempt = hide.corner_attempt.as_mut().ok_or("missing attempt")?;
        attempt.process_start_time = 42;
        engine.on_window_destroyed(810, hide.handle);
        discover_park_fixture(&engine, hide.restore_rect);
        engine.dispatch_hide_and_focus(hide.tx_gen, vec![hide], None);
        engine.drain_pid_worker(810);
        assert_eq!(driver.position_writes.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn fitted_hide_cannot_target_replacement_process_after_wal_delay() {
        let TestEngineHarness { engine, driver, .. } = setup_test_engine();
        engine.set_resize_park_display(1);
        let epoch = engine.on_display_reconfigured(&[
            RawMacOsDisplay {
                cg_display_id: 1,
                name: "laptop".into(),
                appkit_frame: AppKitRect::new(0., 0., 1512., 982.),
                appkit_visible_frame: AppKitRect::new(0., 0., 1512., 949.),
                backing_scale_factor: 2.,
            },
            RawMacOsDisplay {
                cg_display_id: 2,
                name: "external".into(),
                appkit_frame: AppKitRect::new(1512., -98., 1920., 1080.),
                appkit_visible_frame: AppKitRect::new(1512., -98., 1920., 1050.),
                backing_scale_factor: 2.,
            },
        ]);
        let handle = PlatformWindowHandle(8100);
        let frame = Rect::new(1520, 38, 1904, 1033);
        if let Ok(mut g) = driver.layers.lock() {
            g.push((8100, 0));
        }
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(handle, frame);
        }
        let discover = |pid, start| {
            if let Ok(mut g) = driver.start_times.lock() {
                g.insert(pid, start);
            }
            assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
                pid,
                app_id: "com.google.Chrome".into(),
                app_name: "Chrome".into(),
                title: "Test".into(),
                frame,
                app_is_hidden: false,
                snapshot: standard_snapshot(8100, "com.google.Chrome"),
                tab_fingerprint: None,
            }));
        };
        discover(810, 42);
        let mut hide = WindowHideOp {
            handle,
            tx_gen: 1,
            topology_epoch: epoch,
            method: aero_platform::HideMethod::CornerPark,
            park_position: Some(Point::new(-1199, 981)),
            corner_attempt: None,
            resize_park: Some(aero_platform::backend::ResizePark {
                size: Size::new(1200, 800),
                pid: 810,
                process_start_time: 42,
                previous: None,
            }),
            restore_rect: frame,
        };
        engine.on_window_destroyed(810, handle);
        discover(811, 43);
        engine.dispatch_hide_and_focus(1, vec![hide.clone()], None);
        let observed = || {
            driver
                .frames
                .lock()
                .ok()
                .and_then(|g| g.get(&handle).copied())
        };
        assert_eq!(observed(), Some(frame));
        hide.tx_gen = 2;
        if let Some(p) = &mut hide.resize_park {
            p.pid = 811;
        }
        engine.dispatch_hide_and_focus(2, vec![hide.clone()], None);
        assert_eq!(observed(), Some(frame));
        hide.tx_gen = 3;
        if let Some(p) = &mut hide.resize_park {
            p.process_start_time = 43;
        }
        engine.dispatch_hide_and_focus(3, vec![hide], None);
        assert_eq!(observed(), Some(Rect::new(-1199, 981, 1200, 800)));
    }

    #[test]
    fn parking_avoids_spilling_onto_taller_neighbors_or_the_screen_below() {
        let mut h = setup_test_engine();
        let engine = h.engine.with_standard_title_bar(32.0);
        let base = h.initial_monitors.remove(0);
        let screen = |id: &str, rect: Rect| MonitorInfo {
            id: id.into(),
            work_area: rect,
            rect,
            ..base.clone()
        };
        let laptop = screen("laptop", Rect::new(0, 0, 1512, 982));
        let right = screen("right", Rect::new(1512, 0, 1920, 1080));
        let left = screen("left", Rect::new(-2560, 0, 2560, 1440));
        let above = screen("above", Rect::new(0, -1440, 2560, 1440));
        let plan = |source, screens: &[MonitorInfo], size| {
            engine.plan_corner_park_position(source, screens, size, "fixture", false)
        };
        let size = Size::new(744, 932);
        let mut screens = [left, laptop.clone(), right];
        assert_eq!(plan(&laptop, &screens, size), Some(Point::new(3431, 1048)));
        screens.reverse();
        assert_eq!(plan(&laptop, &screens, size), Some(Point::new(3431, 1048)));
        assert_eq!(
            engine.plan_corner_park_position(&laptop, &screens, size, ZOOM_BUNDLE_ID, false),
            Some(Point::new(3432, 1080))
        );
        // A right-side Dock leaves a wide strip inside the full display.
        screens[0].work_area.width -= 60;
        assert_eq!(plan(&laptop, &screens, size), Some(Point::new(-3303, 1408)));
        screens[0].work_area.width += 60;
        screens[2] = above.clone();
        // Even one point on the screen below can make AppKit clamp a parked frame.
        assert_eq!(
            plan(&above, &screens, Size::new(1268, 1393)),
            Some(Point::new(-1267, -1440))
        );
    }

    #[test]
    fn parking_tall_window_above_shorter_screens_keeps_its_size_on_source() {
        let mut h = setup_test_engine();
        let engine = h.engine.with_standard_title_bar(32.0);
        let mut lower = h.initial_monitors.remove(0);
        lower.rect = Rect::new(0, 0, 3440, 982);
        lower.work_area = Rect::new(0, 33, 3440, 949);
        let upper = MonitorInfo {
            id: "upper".into(),
            rect: Rect::new(0, -1440, 2560, 1440),
            work_area: Rect::new(0, -1410, 2560, 1410),
            is_primary: false,
            ..lower.clone()
        };
        let screens = [upper.clone(), lower];
        let target = engine.plan_corner_park_position(
            &upper,
            &screens,
            Size::new(1268, 1393),
            "fixture",
            false,
        );
        assert_eq!(target, Some(Point::new(-1267, -1410)));
    }

    #[test]
    fn parking_reserves_standard_title_bar_before_wal_commit() {
        let mut h = setup_test_engine();
        h.engine = h.engine.with_standard_title_bar(32.0);
        let mut monitor = h.initial_monitors.remove(0);
        monitor.work_area = Rect::new(0, 39, 1800, 1040);
        let plan = |app| {
            h.engine
                .plan_corner_park_position(&monitor, &[], Size::new(888, 1023), app, false)
        };
        assert_eq!(
            plan("io.aerogrid.test.fixture"),
            Some(Point::new(1799, 1047))
        );
        assert_eq!(plan(ZOOM_BUNDLE_ID), Some(Point::new(1800, 1079)));
    }

    #[test]
    fn parking_handles_left_dock_choice_and_invalid_measurements() {
        let mut h = setup_test_engine();
        let mut monitor = h.initial_monitors.remove(0);
        monitor.rect = Rect::new(-1800, -1169, 1800, 1169);
        // Dock on the right forces the left corner on this negative-origin screen.
        monitor.work_area = Rect::new(-1800, -1130, 1710, 1130);
        let plan = |engine: &MacOsEngine<SimMacOsDriver>, width| {
            engine.plan_corner_park_position(
                &monitor,
                std::slice::from_ref(&monitor),
                Size::new(width, 600),
                "app",
                false,
            )
        };
        let engine = h.engine.with_standard_title_bar(28.0);
        assert_eq!(plan(&engine, 800), Some(Point::new(-2599, -28)));
        assert_eq!(plan(&engine, 0), Some(Point::new(-91, -28)));
        for invalid in [0.0, -3.0, f64::NAN, f64::INFINITY] {
            let fallback = setup_test_engine().engine.with_standard_title_bar(invalid);
            assert_eq!(plan(&fallback, 800), Some(Point::new(-2599, -1)));
        }
        let tall = engine.with_standard_title_bar(2000.0);
        assert_eq!(plan(&tall, 800), Some(Point::new(-2599, -1130)));
    }

    #[test]
    fn engine_enforces_stage0_deferral_zoom_park_and_desktop_focus() {
        let TestEngineHarness {
            driver,
            events,
            initial_monitors,
            engine,
            ..
        } = setup_test_engine();

        // 1. Stage 0 mouse-down drag deferral (`#1001`) + Stage 2 CGWindowLayer cache refresh (`H2`).
        if let Ok(mut g) = driver.layers.lock() {
            g.push((101, 0));
        }
        if let Ok(mut g) = driver.start_times.lock() {
            g.insert(500, 42_000);
        }
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(PlatformWindowHandle(101), Rect::new(0, 25, 800, 600));
        }
        driver.left_mouse_down.store(true, Ordering::SeqCst);
        let win = DiscoveredMacOsWindow {
            pid: 500,
            app_id: "com.google.Chrome".to_owned(),
            app_name: "Chrome".to_owned(),
            title: "GitHub".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(101, "com.google.Chrome"),
            tab_fingerprint: None,
        };
        assert!(!engine.on_window_discovered(win));
        driver.left_mouse_down.store(false, Ordering::SeqCst);
        assert_eq!(engine.on_left_mouse_up(), 1);

        // 2. Plan corner park uses exact Zoom 0px offset (`C2`, `C3`).
        assert_eq!(
            engine.plan_corner_park_position(
                &initial_monitors[0],
                &initial_monitors,
                Size::new(800, 600),
                ZOOM_BUNDLE_ID,
                false
            ),
            Some(Point::new(1920, 1080))
        );

        // 3. Desktop focus (`target: None`) immediately emits `FocusApplied { target: None }` (`H7`).
        engine.dispatch_hide_and_focus(
            1,
            Vec::new(),
            Some(FocusOp {
                target: None,
                focus_gen: 7,
                raise: true,
            }),
        );
        let saw_desktop_focus = events.lock().is_ok_and(|g| {
            g.iter().any(|ev| {
                matches!(
                    ev,
                    PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::FocusApplied {
                            focus_gen: 7,
                            target: None
                        },
                        ..
                    }
                )
            })
        });
        assert!(saw_desktop_focus);
    }

    #[test]
    fn carbon_press_preserves_registration_and_rejects_superseded_callbacks() {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();
        if let Ok(mut g) = driver.hotkey_failures.lock() {
            g.push((2, crate::keymap::OSSTATUS_EVENT_INTERNAL_ERR));
        }
        let mut keymap = CompiledKeymap {
            mode: "main".to_owned(),
            bindings: vec![
                CompiledBinding {
                    id: 1,
                    raw_notation: "alt-h".to_owned(),
                    modifiers: KeyModifiers::ALT,
                    logical_key: LogicalKey("h".to_owned()),
                    ansi_physical_key: PhysicalKey::H,
                    repeatable: false,
                },
                CompiledBinding {
                    id: 2,
                    raw_notation: "alt-j".to_owned(),
                    modifiers: KeyModifiers::ALT,
                    logical_key: LogicalKey("j".to_owned()),
                    ansi_physical_key: PhysicalKey::J,
                    repeatable: false,
                },
            ],
        };
        let registered = || {
            driver
                .carbon_specs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[0]
                .clone()
        };
        engine.install_initial_keymap(&keymap, |warnings| {
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains("alt-j"));
        });
        let startup = registered();
        assert!(engine.on_carbon_hotkey_fired(&startup));
        assert!(events.lock().is_ok_and(|g| matches!(g.last(),
            Some(PlatformEvent::MacHotkeyPressed { binding_id: 1, mode, registration: None, .. }) if mode == "main"
        )));
        keymap.mode = "service".into();
        engine.set_active_bindings_async(CommandToken(1), "service", Arc::new(keymap));
        let spec = registered();
        assert!(engine.on_carbon_hotkey_fired(&spec));
        assert!(!engine.on_carbon_hotkey_fired(&startup));
        assert!(events.lock().is_ok_and(|g| matches!(g.last(),
            Some(PlatformEvent::MacHotkeyPressed { binding_id: 1, mode, registration: Some(CommandToken(1)), .. }) if mode == "service"
        )));
    }

    #[test]
    fn recovery_evidence_unknown_pid_or_missing_ax_frame_is_not_success() {
        let TestEngineHarness { driver, engine, .. } = setup_test_engine();
        let entry = RecoveryEntry {
            handle: PlatformWindowHandle(101),
            pid: 500,
            process_start_time: 42_000,
            restore_rect: Rect::new(8, 33, 800, 600),
            parked_corner_pos: Some(Point::new(1919, 1048)),
            hide_method: HideMethod::CornerPark,
            parked_size: None,
            taskbar_removed: false,
        };
        for (start, failures) in [(None, 1), (Some(42_000), 1), (Some(99_000), 0)] {
            if let Some(start) = start {
                driver
                    .start_times
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(500, start);
            }
            let result = engine
                .restore_all_windows_blocking(std::slice::from_ref(&entry), Duration::from_secs(1));
            assert_eq!(
                (result.restored, result.failed),
                (0, failures),
                "start: {start:?}"
            );
        }
    }

    #[test]
    fn recovery_evidence_refused_position_fails_then_retry_restores_only_parked_window() {
        let TestEngineHarness { driver, engine, .. } = setup_test_engine();
        let parked = Rect::new(1919, 1048, 800, 600);
        let visible = Rect::new(155, 122, 500, 300);
        let target = Rect::new(8, 33, 800, 600);
        let entries = [101, 102].map(|id| RecoveryEntry {
            handle: PlatformWindowHandle(id),
            pid: 500,
            process_start_time: 42_000,
            restore_rect: target,
            parked_corner_pos: Some(Point::new(parked.x, parked.y)),
            hide_method: HideMethod::CornerPark,
            parked_size: None,
            taskbar_removed: false,
        });
        driver
            .start_times
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(500, 42_000);
        driver
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend([(entries[0].handle, parked), (entries[1].handle, visible)]);
        for (refuse, expected) in [(true, parked), (false, target)] {
            driver.refuse_position.store(refuse, Ordering::SeqCst);
            let summary = engine.restore_all_windows_blocking(&entries, Duration::from_secs(1));
            let frames = driver
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(frames[&entries[0].handle], expected);
            assert_eq!(frames[&entries[1].handle], visible);
            assert_eq!(
                (summary.restored, summary.failed),
                (usize::from(!refuse), usize::from(refuse))
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn engine_enforces_topology_epoch_advancement_and_idempotent_wal_recovery() {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();
        if let Ok(mut g) = driver.layers.lock() {
            g.push((101, 0));
        }
        if let Ok(mut g) = driver.start_times.lock() {
            g.insert(500, 42_000);
        }
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(PlatformWindowHandle(101), Rect::new(0, 25, 800, 600));
        }
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 500,
            app_id: "com.google.Chrome".to_owned(),
            app_name: "Chrome".to_owned(),
            title: "GitHub".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(101, "com.google.Chrome"),
            tab_fingerprint: None,
        }));

        // 5. Hotplug topology epoch advances strictly past max_seen_plan_epoch (`H3`).
        engine.dispatch_show_and_move(
            2,
            vec![WindowShowMoveOp {
                handle: PlatformWindowHandle(101),
                tx_gen: 1,
                topology_epoch: 5,
                unhide: false,
                target_rect: Rect::new(0, 25, 960, 1054),
                is_floating: false,
                is_native_fullscreen: false,
                cross_dpi_move: false,
            }],
        );
        let new_epoch = engine.on_display_reconfigured(&[RawMacOsDisplay {
            cg_display_id: 1,
            name: "Built-in".to_owned(),
            appkit_frame: AppKitRect::new(0.0, 0.0, 1920.0, 1080.0),
            appkit_visible_frame: AppKitRect::new(0.0, 0.0, 1920.0, 1055.0),
            backing_scale_factor: 2.0,
        }]);
        assert_eq!(new_epoch, 6);

        // Stale epoch 5 op MUST now be dropped with `DroppedStaleEpoch` (`H3`).
        engine.dispatch_show_and_move(
            3,
            vec![WindowShowMoveOp {
                handle: PlatformWindowHandle(101),
                tx_gen: 2,
                topology_epoch: 5,
                unhide: false,
                target_rect: Rect::new(0, 25, 500, 500),
                is_floating: false,
                is_native_fullscreen: false,
                cross_dpi_move: false,
            }],
        );
        let saw_stale_drop = events.lock().is_ok_and(|g| {
            g.iter().any(|ev| {
                matches!(
                    ev,
                    PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::DroppedStaleEpoch { tx_gen: 2, .. },
                        ..
                    }
                )
            })
        });
        assert!(saw_stale_drop);

        // 6. Park window 101 in corner and verify `restore_all_windows_blocking` restores it idempotently!
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(PlatformWindowHandle(101), Rect::new(1919, 1079, 960, 1054));
        }
        let summary = engine.restore_all_windows_blocking(
            &[RecoveryEntry {
                handle: PlatformWindowHandle(101),
                pid: 500,
                process_start_time: 42_000,
                restore_rect: Rect::new(0, 25, 960, 1054),
                parked_corner_pos: Some(Point::new(1919, 1079)),
                hide_method: HideMethod::CornerPark,
                parked_size: None,
                taskbar_removed: false,
            }],
            Duration::from_secs(1),
        );
        assert_eq!(
            summary,
            RestoreSummary {
                restored: 1,
                failed: 0
            }
        );
        assert_eq!(
            driver
                .frames
                .lock()
                .ok()
                .and_then(|g| g.get(&PlatformWindowHandle(101)).copied()),
            Some(Rect::new(0, 25, 960, 1054))
        );
    }

    #[test]
    fn engine_cancels_stage0_ghost_on_destroy_and_tracks_focus_across_tab_remap() {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();

        // H4: Tab dragged out while mouse down, then dragged back (destroyed) before mouse-up ->
        // ZERO ghost `WindowCreated` or stray `WindowDestroyed` events!
        driver.left_mouse_down.store(true, Ordering::SeqCst);
        assert!(!engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 600,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "Dragged Tab".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(500, "com.apple.Safari"),
            tab_fingerprint: None,
        }));
        engine.on_window_destroyed(600, PlatformWindowHandle(500));
        driver.left_mouse_down.store(false, Ordering::SeqCst);
        assert_eq!(engine.on_left_mouse_up(), 0);
        assert!(events.lock().is_ok_and(|g| g.is_empty()));

        // M2: `last_known_native_focused` updates across `on_main_window_changed` and `on_window_destroyed`.
        let fp = aero_classify::macos::AxNativeTabGroupFingerprint {
            ax_subrole: "AXStandardWindow".to_owned(),
            has_close_button: true,
            has_fullscreen_button: true,
            has_minimize_button: true,
        };
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 600,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "Tab A".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(501, "com.apple.Safari"),
            tab_fingerprint: Some(fp.clone()),
        }));
        assert!(engine.on_native_focus_changed(Some(PlatformWindowHandle(501)), false));
        assert!(engine.on_main_window_changed(
            600,
            &[ObservedTabWindow {
                cg_window_id: 502,
                fingerprint: fp,
                title: "Tab B".to_owned(),
                frame: Some(Rect::new(0, 25, 800, 600)),
            }]
        ));
        // Now `last_known_native_focused` is `Some(502)`, so re-focusing `Some(501)` is NOT dropped!
        assert!(engine.on_native_focus_changed(Some(PlatformWindowHandle(501)), false));
        // Destroying `501` clears `last_known_native_focused`, so a later `Some(501)` is NOT dropped!
        engine.on_window_destroyed(600, PlatformWindowHandle(501));
        assert!(engine.on_native_focus_changed(Some(PlatformWindowHandle(501)), false));
    }

    #[test]
    fn engine_fans_out_multi_pid_titles_in_order_and_cleans_up_on_app_terminated() {
        let TestEngineHarness { events, engine, .. } = setup_test_engine();

        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 701,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "One".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(7010, "com.apple.Safari"),
            tab_fingerprint: None,
        }));
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 702,
            app_id: "com.apple.Terminal".to_owned(),
            app_name: "Terminal".to_owned(),
            title: "Two".to_owned(),
            frame: Rect::new(800, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(7020, "com.apple.Terminal"),
            tab_fingerprint: None,
        }));
        if let Ok(mut g) = events.lock() {
            g.clear();
        }

        // Multi-PID + unknown handle gather MUST return one combined ordered `WindowTitles` (`C1`).
        let h1 = PlatformWindowHandle(7010);
        let h_missing = PlatformWindowHandle(9999);
        let h2 = PlatformWindowHandle(7020);
        engine.fetch_window_titles_async(CommandToken(42), vec![h2, h_missing, h1]);
        let title_replies: Vec<_> = events
            .lock()
            .map(|g| {
                g.iter()
                    .filter_map(|ev| match ev {
                        PlatformEvent::RpcResult {
                            token: CommandToken(42),
                            result: Ok(RpcPayload::WindowTitles(v)),
                            ..
                        } => Some(v.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(title_replies.len(), 1);
        assert_eq!(
            title_replies[0],
            vec![
                (h2, Some("Title-7020".to_owned())),
                (h_missing, None),
                (h1, Some("Title-7010".to_owned())),
            ]
        );

        // `on_app_terminated(701)` MUST emit `WindowDestroyed(7010)` without disturbing PID 702 (`H1`).
        if let Ok(mut g) = events.lock() {
            g.clear();
        }
        engine.on_app_terminated(701);
        let destroyed: Vec<_> = events
            .lock()
            .map(|g| {
                g.iter()
                    .filter_map(|ev| match ev {
                        PlatformEvent::WindowDestroyed { handle, .. } => Some(*handle),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(destroyed, vec![h1]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn engine_async_pid_drain_eui_timer_rearm_and_mark_all_stopped_blocks_late_hides() {
        let TestEngineHarness {
            driver,
            clock,
            engine,
            ..
        } = setup_test_engine();
        let pid = 810u32;
        let h = PlatformWindowHandle(8100);
        if let Ok(mut g) = driver.layers.lock() {
            g.push((8100, 0));
        }
        if let Ok(mut g) = driver.eui.lock() {
            g.insert(pid, true);
        }
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(h, Rect::new(0, 25, 800, 600));
        }
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid,
            app_id: "com.google.Chrome".to_owned(),
            app_name: "Chrome".to_owned(),
            title: "Tab".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(8100, "com.google.Chrome"),
            tab_fingerprint: None,
        }));

        // Switch to `DroppedUnavailable`: NEVER runs inline (`H7`).
        if let Ok(mut m) = driver.drain_mode.lock() {
            *m = PidDrainSchedule::DroppedUnavailable;
        }
        engine.dispatch_show_and_move(
            1,
            vec![WindowShowMoveOp {
                handle: h,
                tx_gen: 1,
                topology_epoch: 1,
                unhide: false,
                target_rect: Rect::new(10, 35, 900, 700),
                is_floating: false,
                is_native_fullscreen: false,
                cross_dpi_move: false,
            }],
        );
        assert_eq!(
            driver.frames.lock().ok().and_then(|g| g.get(&h).copied()),
            Some(Rect::new(0, 25, 800, 600)),
            "DroppedUnavailable MUST NOT fall back to inline AX execution (`H7`)"
        );

        // Switch to `AsyncScheduled`: records wake, does not run until worker drains.
        if let Ok(mut m) = driver.drain_mode.lock() {
            *m = PidDrainSchedule::AsyncScheduled;
        }
        engine.dispatch_show_and_move(
            2,
            vec![WindowShowMoveOp {
                handle: h,
                tx_gen: 2,
                topology_epoch: 1,
                unhide: false,
                target_rect: Rect::new(20, 40, 920, 720),
                is_floating: false,
                is_native_fullscreen: false,
                cross_dpi_move: false,
            }],
        );
        assert_eq!(
            driver
                .scheduled_drains
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            vec![pid]
        );
        engine.drain_pid_worker(pid);
        assert_eq!(
            driver.frames.lock().ok().and_then(|g| g.get(&h).copied()),
            Some(Rect::new(20, 40, 920, 720))
        );
        assert_eq!(
            driver
                .armed_eui_timers
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            vec![pid]
        );

        // Early timer fire (at 99.999 ms) MUST return a re-arm delay instead of `None` (`H3`).
        let _ = clock.advance_us(99_999);
        let early_retry = engine.sweep_pid_eui_restore(pid, false);
        assert_eq!(early_retry, Some(Duration::from_millis(1)));

        // Hung `PendingRestore` after 100 ms MUST return 1 s backoff (`H3`).
        driver.fail_eui_restore_once.store(true, Ordering::SeqCst);
        let _ = clock.advance_us(10);
        let pending_retry = engine.sweep_pid_eui_restore(pid, false);
        assert_eq!(pending_retry, Some(Duration::from_secs(1)));

        // Forced teardown restore clears EUI cleanly (`H1`).
        assert_eq!(engine.sweep_pid_eui_restore(pid, true), None);
        assert_eq!(
            driver.eui.lock().ok().and_then(|g| g.get(&pid).copied()),
            Some(true)
        );

        // `mark_all_stopped()` prevents any late `drain_pid_worker` from executing hides (`H1`).
        engine.dispatch_hide_and_focus(
            3,
            vec![WindowHideOp {
                handle: h,
                tx_gen: 3,
                topology_epoch: 1,
                method: aero_platform::HideMethod::CornerPark,
                corner_attempt: None,
                resize_park: None,
                park_position: Some(Point::new(1919, 1079)),
                restore_rect: Rect::new(20, 40, 920, 720),
            }],
            None,
        );
        engine.mark_all_stopped();
        engine.drain_pid_worker(pid);
        assert_eq!(
            driver.frames.lock().ok().and_then(|g| g.get(&h).copied()),
            Some(Rect::new(20, 40, 920, 720)),
            "mark_all_stopped MUST block late hides from racing clean-shutdown restore (`H1`)"
        );
    }

    #[test]
    fn engine_app_terminated_mid_multi_pid_title_gather_completes_without_hanging() {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();
        if let Ok(mut m) = driver.drain_mode.lock() {
            *m = PidDrainSchedule::AsyncScheduled;
        }
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 801,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "One".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(8010, "com.apple.Safari"),
            tab_fingerprint: None,
        }));
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 802,
            app_id: "com.apple.Terminal".to_owned(),
            app_name: "Terminal".to_owned(),
            title: "Two".to_owned(),
            frame: Rect::new(800, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(8020, "com.apple.Terminal"),
            tab_fingerprint: None,
        }));
        if let Ok(mut g) = events.lock() {
            g.clear();
        }

        let h1 = PlatformWindowHandle(8010);
        let h2 = PlatformWindowHandle(8020);
        engine.fetch_window_titles_async(CommandToken(99), vec![h2, h1]);
        // Only PID 801 drains; PID 802 terminates mid-gather before draining (`M2`)!
        engine.drain_pid_worker(801);
        engine.on_app_terminated(802);

        let replies: Vec<_> = events
            .lock()
            .map(|g| {
                g.iter()
                    .filter_map(|ev| match ev {
                        PlatformEvent::RpcResult {
                            token: CommandToken(99),
                            result: Ok(RpcPayload::WindowTitles(v)),
                            ..
                        } => Some(v.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(replies.len(), 1);
        assert_eq!(
            replies[0],
            vec![(h2, None), (h1, Some("Title-8010".to_owned()))]
        );
    }

    #[test]
    fn launch_scan_requires_foreground_and_cannot_be_rearmed_by_adoption() {
        for source in [
            AppScan::Inventory,
            AppScan::Activation,
            AppScan::Unhide,
            AppScan::Retry,
        ] {
            let mut scan = LaunchScan::default();
            assert_eq!(scan.begin(source, true, false), Some(false));
            assert_eq!(scan.begin(AppScan::Launch, true, false), Some(false));
        }
        let mut scan = LaunchScan::default();
        assert_eq!(scan.begin(AppScan::Launch, false, false), None);
        assert!(scan.awaiting_scan());
        let mut hidden = scan;
        hidden.visibility_changed();
        assert!(hidden.awaiting_scan());
        assert_eq!(hidden.begin(AppScan::Activation, true, false), Some(false));
        assert_eq!(scan.begin(AppScan::Retry, false, false), Some(false));
        assert_eq!(scan.begin(AppScan::Activation, true, false), Some(false));
        let mut hidden = LaunchScan::default();
        assert_eq!(hidden.begin(AppScan::Launch, true, true), Some(false));
        assert_eq!(hidden.begin(AppScan::Unhide, true, false), Some(false));
    }

    #[test]
    fn foreground_launch_scan_wins_ax_race_only_once() -> Result<(), &'static str> {
        for activated in [false, true] {
            let TestEngineHarness { engine, events, .. } = setup_test_engine();
            let mut scan = LaunchScan::default();
            let created = if activated {
                assert_eq!(scan.begin(AppScan::Launch, false, false), None);
                scan.begin(AppScan::Activation, true, false)
            } else {
                scan.begin(AppScan::Launch, true, false)
            };
            let window = DiscoveredMacOsWindow {
                pid: 810,
                app_id: "org.whispersystems.signal-desktop".into(),
                app_name: "Signal".into(),
                title: String::new(),
                frame: Rect::new(0, 25, 800, 600),
                app_is_hidden: false,
                snapshot: standard_snapshot(8100, "org.whispersystems.signal-desktop"),
                tab_fingerprint: None,
            };
            for created in [created.ok_or("launch did not settle")?, true] {
                assert_eq!(
                    engine.on_window_observed_if_alive(
                        PendingMacOsWindow {
                            window: window.clone(),
                            created
                        },
                        &|| true,
                    ),
                    MacOsDiscoveryOutcome::Registered
                );
            }
            let events = events.lock().map_err(|_| "events")?;
            assert!(matches!(events.as_slice(), [
                PlatformEvent::MacWindowCreated { lifetime: first, .. },
                PlatformEvent::MacWindowDiscovered { lifetime: duplicate, .. },
            ] if first == duplicate));
            assert_eq!(scan.begin(AppScan::Launch, true, false), Some(false));
        }
        Ok(())
    }

    #[test]
    fn launch_requires_fresh_visible_ax_creation_even_after_mouse_up() -> Result<(), &'static str> {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();
        let observe = |wid, created, hidden| {
            engine.on_window_observed_if_alive(
                PendingMacOsWindow {
                    created,
                    window: DiscoveredMacOsWindow {
                        pid: 810,
                        app_id: "fixture".into(),
                        app_name: "Fixture".into(),
                        title: String::new(),
                        frame: Rect::new(0, 25, 800, 600),
                        app_is_hidden: hidden,
                        snapshot: standard_snapshot(wid, "fixture"),
                        tab_fingerprint: None,
                    },
                },
                &|| true,
            )
        };
        driver.left_mouse_down.store(true, Ordering::SeqCst);
        for (wid, created) in [(1, false), (1, true), (2, true)] {
            assert_eq!(
                observe(wid, created, false),
                MacOsDiscoveryOutcome::DeferredStage0
            );
        }
        driver.left_mouse_down.store(false, Ordering::SeqCst);
        assert_eq!(engine.on_left_mouse_up(), 2);
        assert_eq!(observe(2, true, false), MacOsDiscoveryOutcome::Registered);
        assert_eq!(observe(3, true, true), MacOsDiscoveryOutcome::Registered);
        let events = events.lock().map_err(|_| "events")?;
        let registrations: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                PlatformEvent::MacWindowCreated { info, lifetime, .. } => {
                    Some((info.handle.0, true, lifetime))
                }
                PlatformEvent::MacWindowDiscovered { info, lifetime, .. } => {
                    Some((info.handle.0, false, lifetime))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            registrations
                .iter()
                .map(|&(id, launch, _)| (id, launch))
                .collect::<Vec<_>>(),
            [(1, false), (2, true), (2, false), (3, false)]
        );
        assert_eq!(registrations[1].2, registrations[2].2);
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn engine_stage0_detailed_outcome_initial_keymap_app_hidden_and_restore_override() {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();

        // Stage-1 lock screen -> Ignored (`C5`).
        assert_eq!(
            engine.on_window_discovered_detailed(DiscoveredMacOsWindow {
                pid: 900,
                app_id: LOCK_SCREEN_BUNDLE_ID.to_owned(),
                app_name: "loginwindow".to_owned(),
                title: String::new(),
                frame: Rect::new(0, 0, 1920, 1080),
                app_is_hidden: false,
                snapshot: standard_snapshot(9000, LOCK_SCREEN_BUNDLE_ID),
                tab_fingerprint: None,
            }),
            MacOsDiscoveryOutcome::Ignored
        );

        // Stage-0 mouse-down -> DeferredStage0 + offloaded `schedule_stage0_flush` (`C5`).
        driver.left_mouse_down.store(true, Ordering::SeqCst);
        driver.capture_stage0_flush.store(true, Ordering::SeqCst);
        let deferred_win = DiscoveredMacOsWindow {
            pid: 901,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "Dragged".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(9010, "com.apple.Safari"),
            tab_fingerprint: None,
        };
        assert_eq!(
            engine.on_window_discovered_detailed(deferred_win),
            MacOsDiscoveryOutcome::DeferredStage0
        );
        driver.left_mouse_down.store(false, Ordering::SeqCst);
        assert_eq!(engine.on_left_mouse_up(), 1);
        let offloaded = driver
            .captured_stage0_windows
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        assert_eq!(offloaded.len(), 1);
        assert!(engine.register_deferred_window_on_worker(offloaded[0].clone()));
        assert!(engine.is_window_tracked(PlatformWindowHandle(9010)));

        // App hidden state change emits `WindowStateChanged { is_app_hidden: Some(true) }` (`M5`).
        if let Ok(mut g) = events.lock() {
            g.clear();
        }
        engine.on_app_hidden_state_changed(901, true);
        let hidden_events: usize = events.lock().map_or(0, |g| {
            g.iter()
                .filter(|ev| {
                    matches!(
                        ev,
                        PlatformEvent::WindowStateChanged {
                            handle: PlatformWindowHandle(9010),
                            is_app_hidden: Some(true),
                            ..
                        }
                    )
                })
                .count()
        });
        assert_eq!(hidden_events, 1);

        // `install_initial_keymap` formats Sequoia `-9868` conflict warnings (`M8`).
        if let Ok(mut f) = driver.hotkey_failures.lock() {
            f.push((7, crate::keymap::OSSTATUS_EVENT_HOTKEY_EXISTS_ERR));
        }
        let keymap = CompiledKeymap {
            mode: "main".to_owned(),
            bindings: vec![aero_platform::CompiledBinding {
                id: 7,
                raw_notation: "alt-h".to_owned(),
                modifiers: aero_platform::KeyModifiers::ALT,
                logical_key: aero_platform::LogicalKey("h".to_owned()),
                ansi_physical_key: aero_platform::PhysicalKey::H,
                repeatable: false,
            }],
        };
        let warnings_out = Arc::new(Mutex::new(Vec::new()));
        let warnings_ref = Arc::clone(&warnings_out);
        engine.install_initial_keymap(&keymap, move |w| {
            if let Ok(mut g) = warnings_ref.lock() {
                *g = w;
            }
        });
        let warnings = warnings_out.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("alt-h"));

        // `restore_windows_blocking_override` takes precedence (`M8`).
        if let Ok(mut ov) = driver.restore_override.lock() {
            *ov = Some(RestoreSummary {
                restored: 3,
                failed: 1,
            });
        }
        assert_eq!(
            engine.restore_all_windows_blocking(&[], Duration::from_secs(1)),
            RestoreSummary {
                restored: 3,
                failed: 1
            }
        );
    }

    #[test]
    fn engine_programmatic_focus_syncs_last_known_native_focus_for_cmd_tab_unhide() {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();
        let h1 = PlatformWindowHandle(7101);
        let h2 = PlatformWindowHandle(7102);
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(h1, Rect::new(0, 25, 800, 600));
            g.insert(h2, Rect::new(800, 25, 800, 600));
        }
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 100,
            app_id: "com.apple.Terminal".to_owned(),
            app_name: "Terminal".to_owned(),
            title: "Term".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(7101, "com.apple.Terminal"),
            tab_fingerprint: None,
        }));
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: 200,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "Web".to_owned(),
            frame: Rect::new(800, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(7102, "com.apple.Safari"),
            tab_fingerprint: None,
        }));

        // Initial native focus is `h1`.
        assert!(engine.on_native_focus_changed(Some(h1), false));
        // Duplicate native focus on `h1` is change-gated.
        assert!(!engine.on_native_focus_changed(Some(h1), false));

        // Programmatically focus `h2` (no intermediate OS `AXFocusedWindowChanged` arrives!).
        engine.dispatch_hide_and_focus(
            1,
            Vec::new(),
            Some(FocusOp {
                target: Some(h2),
                focus_gen: 1,
                raise: true,
            }),
        );

        // User `Cmd+Tab`s back to `h1` -> MUST NOT be dropped (`H3`)!
        if let Ok(mut g) = events.lock() {
            g.clear();
        }
        assert!(
            engine.on_native_focus_changed(Some(h1), false),
            "programmatic focus to h2 MUST sync last_known_native_focused so Cmd+Tab back to h1 fires"
        );
        let saw_h1_focus = events.lock().is_ok_and(|g| {
            g.iter().any(|ev| {
                matches!(
                    ev,
                    PlatformEvent::WindowFocused {
                        handle: Some(h),
                        explicit_user_click: false,
                        ..
                    } if *h == h1
                )
            })
        });
        assert!(saw_h1_focus);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn engine_auto_unhide_circuit_breaker_dedup_and_runtime_config_flip() {
        let TestEngineHarness {
            driver,
            clock,
            events,
            engine,
            ..
        } = setup_test_engine();
        let pid = 300u32;
        let h = PlatformWindowHandle(7300);
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(h, Rect::new(0, 25, 800, 600));
        }

        let count_hidden_events = || {
            events.lock().map_or(0, |g| {
                g.iter()
                    .filter(|ev| {
                        matches!(
                            ev,
                            PlatformEvent::WindowStateChanged {
                                handle,
                                is_app_hidden: Some(true),
                                ..
                            } if *handle == h
                        )
                    })
                    .count()
            })
        };

        // Starts with `ParkHiddenApps` (`automatically_unhide == false`): hidden window does NOT
        // unhide and emits a follow-up `WindowStateChanged { is_app_hidden: Some(true) }` so the
        // Brain parks it into `NativeHiddenApp` (`M1`).
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "Hidden".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: true,
            snapshot: standard_snapshot(7300, "com.apple.Safari"),
            tab_fingerprint: None,
        }));
        assert_eq!(
            driver
                .unhid_pids
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            Vec::<u32>::new()
        );
        assert_eq!(
            count_hidden_events(),
            1,
            "discovered already-hidden window with auto-unhide OFF MUST emit is_app_hidden=true (`M1`)"
        );
        assert!(
            events.lock().is_ok_and(|g| g.iter().any(|ev| matches!(
                ev,
                PlatformEvent::MacWindowDiscovered { info, .. }
                    if info.handle == h && info.is_app_hidden
            ))),
            "MacWindowDiscovered MUST carry info.is_app_hidden == true when auto-unhide is OFF"
        );

        // Live `reload-config` flips `automatically-unhide-macos-hidden-apps = true` -> immediately unhides PID 300 once!
        if let Ok(mut g) = events.lock() {
            g.clear();
        }
        engine.on_runtime_config_changed(RuntimeBackendConfig {
            automatically_unhide_macos_hidden_apps: true,
            focus_follows_mouse: false,
            use_physical_preset: false,
            wm_active: true,
            kde_modal_overlay: false,
        });
        assert_eq!(
            driver
                .unhid_pids
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            vec![pid]
        );

        // Duplicate `NSWorkspaceDidHide` + `AXApplicationHidden` within 250ms is deduplicated (`C4`)
        // and suppressed from emitting `is_app_hidden=true`.
        let _ = clock.advance_ms(100);
        engine.on_app_hidden_state_changed(pid, true);
        assert_eq!(
            driver
                .unhid_pids
                .lock()
                .map(|g| g.len())
                .unwrap_or_default(),
            1
        );
        assert_eq!(count_hidden_events(), 0);

        // 2 more hides spaced 300ms apart reach the 3-in-2s cap (still suppressed from Brain parking);
        // 4th trips 30s breaker (`C4`) AND emits `WindowStateChanged { is_app_hidden: Some(true) }`
        // so the Brain parks the window cleanly into `NativeHiddenApp` instead of leaving a phantom hole (`M1`).
        let _ = clock.advance_ms(300);
        engine.on_app_hidden_state_changed(pid, true);
        let _ = clock.advance_ms(300);
        engine.on_app_hidden_state_changed(pid, true);
        assert_eq!(count_hidden_events(), 0);
        let _ = clock.advance_ms(300);
        engine.on_app_hidden_state_changed(pid, true);
        assert_eq!(
            driver
                .unhid_pids
                .lock()
                .map(|g| g.len())
                .unwrap_or_default(),
            3,
            "4th rapid hide MUST trip 30s auto-unhide circuit breaker"
        );
        assert_eq!(
            count_hidden_events(),
            1,
            "breaker-tripped hide MUST emit is_app_hidden=true so Brain parks window (`M1`)"
        );

        // While breaker is tripped for `pid`, discovering another hidden window MUST set `info.is_app_hidden == true`.
        let h_breaker = PlatformWindowHandle(7302);
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(h_breaker, Rect::new(0, 25, 800, 600));
        }
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "BreakerHidden".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: true,
            snapshot: standard_snapshot(7302, "com.apple.Safari"),
            tab_fingerprint: None,
        }));
        assert!(
            events.lock().is_ok_and(|g| g.iter().any(|ev| matches!(
                ev,
                PlatformEvent::MacWindowDiscovered { info, .. }
                    if info.handle == h_breaker && info.is_app_hidden
            ))),
            "MacWindowDiscovered MUST carry info.is_app_hidden == true while breaker is tripped"
        );

        // After 31s cooldown, auto-unhide recovers; flipping config back to `false` pauses it again
        // and causes hides to emit `is_app_hidden=true`.
        let _ = clock.advance_ms(31_000);
        engine.on_app_hidden_state_changed(pid, true);
        assert_eq!(
            driver
                .unhid_pids
                .lock()
                .map(|g| g.len())
                .unwrap_or_default(),
            4
        );
        assert_eq!(count_hidden_events(), 1);

        // Fresh hidden PID with auto-unhide ON sets `info.is_app_hidden == false`.
        let pid_on = 301u32;
        let h_on = PlatformWindowHandle(7301);
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(h_on, Rect::new(0, 25, 800, 600));
        }
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid: pid_on,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "AutoUnhide".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: true,
            snapshot: standard_snapshot(7301, "com.apple.Safari"),
            tab_fingerprint: None,
        }));
        assert!(
            events.lock().is_ok_and(|g| g.iter().any(|ev| matches!(
                ev,
                PlatformEvent::MacWindowDiscovered { info, .. }
                    if info.handle == h_on && !info.is_app_hidden
            ))),
            "MacWindowDiscovered MUST carry info.is_app_hidden == false when auto-unhide is active"
        );
        engine.on_runtime_config_changed(RuntimeBackendConfig {
            automatically_unhide_macos_hidden_apps: false,
            focus_follows_mouse: false,
            use_physical_preset: false,
            wm_active: true,
            kde_modal_overlay: false,
        });
        let _ = clock.advance_ms(1_000);
        engine.on_app_hidden_state_changed(pid, true);
        assert_eq!(
            driver
                .unhid_pids
                .lock()
                .map(|g| g.len())
                .unwrap_or_default(),
            5 // 4 for `pid` + 1 for `pid_on`
        );
        assert_eq!(count_hidden_events(), 2);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn engine_native_fullscreen_minimize_and_app_terminated_fails_queued_control_tokens() {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();
        let pid = 400u32;
        let h = PlatformWindowHandle(7400);
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(h, Rect::new(0, 25, 800, 600));
        }
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "Doc".to_owned(),
            frame: Rect::new(0, 25, 800, 600),
            app_is_hidden: false,
            snapshot: standard_snapshot(7400, "com.apple.Safari"),
            tab_fingerprint: None,
        }));
        if let Ok(mut g) = events.lock() {
            g.clear();
        }

        // 1. Set fullscreen on -> changed=true, active=true; repeat -> changed=false, active=true;
        //    toggle -> changed=true, active=false; minimize -> changed=true, active=true.
        engine.set_native_window_state_async(
            CommandToken(1),
            h,
            NativeWindowStateOp::SetFullscreen(Some(true)),
        );
        engine.set_native_window_state_async(
            CommandToken(2),
            h,
            NativeWindowStateOp::SetFullscreen(Some(true)),
        );
        engine.set_native_window_state_async(
            CommandToken(3),
            h,
            NativeWindowStateOp::SetFullscreen(None),
        );
        engine.set_native_window_state_async(CommandToken(4), h, NativeWindowStateOp::Minimize);

        let replies: Vec<(CommandToken, Result<RpcPayload, PlatformError>)> = events
            .lock()
            .map(|g| {
                g.iter()
                    .filter_map(|ev| match ev {
                        PlatformEvent::RpcResult { token, result, .. } => {
                            Some((*token, result.clone()))
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            replies,
            vec![
                (
                    CommandToken(1),
                    Ok(RpcPayload::NativeWindowStateApplied {
                        changed: true,
                        active: true,
                    })
                ),
                (
                    CommandToken(2),
                    Ok(RpcPayload::NativeWindowStateApplied {
                        changed: false,
                        active: true,
                    })
                ),
                (
                    CommandToken(3),
                    Ok(RpcPayload::NativeWindowStateApplied {
                        changed: true,
                        active: false,
                    })
                ),
                (
                    CommandToken(4),
                    Ok(RpcPayload::NativeWindowStateApplied {
                        changed: true,
                        active: true,
                    })
                ),
            ]
        );

        // 2. If app terminates while a `SetNativeState` token is queued in an async mailbox,
        //    `on_app_terminated` MUST fail the queued token immediately with `WindowGone` (`C5`).
        if let Ok(mut m) = driver.drain_mode.lock() {
            *m = PidDrainSchedule::AsyncScheduled;
        }
        if let Ok(mut g) = events.lock() {
            g.clear();
        }
        engine.set_native_window_state_async(
            CommandToken(5),
            h,
            NativeWindowStateOp::SetFullscreen(Some(true)),
        );
        engine.on_app_terminated(pid);
        let saw_gone = events.lock().is_ok_and(|g| {
            g.iter().any(|ev| {
                matches!(
                    ev,
                    PlatformEvent::RpcResult {
                        token: CommandToken(5),
                        result: Err(PlatformError::WindowGone),
                        ..
                    }
                )
            })
        });
        assert!(
            saw_gone,
            "on_app_terminated MUST fail queued control tokens immediately with WindowGone"
        );
    }

    #[test]
    fn engine_native_tab_remap_tracks_updated_tiled_frame_and_corroborates_active_wid() {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();
        let pid = 777u32;
        let launch_frame = Rect::new(50, 50, 600, 400);
        let tiled_frame = Rect::new(0, 25, 960, 1054);
        let h1 = PlatformWindowHandle(501);
        let h2 = PlatformWindowHandle(502);
        let fp = aero_classify::macos::AxNativeTabGroupFingerprint {
            ax_subrole: "AXStandardWindow".to_owned(),
            has_close_button: true,
            has_fullscreen_button: true,
            has_minimize_button: true,
        };
        if let Ok(mut g) = driver.frames.lock() {
            g.insert(h1, launch_frame);
        }
        assert!(engine.on_window_discovered(DiscoveredMacOsWindow {
            pid,
            app_id: "com.apple.Safari".to_owned(),
            app_name: "Safari".to_owned(),
            title: "Tab 1".to_owned(),
            frame: launch_frame,
            app_is_hidden: false,
            snapshot: standard_snapshot(501, "com.apple.Safari"),
            tab_fingerprint: Some(fp.clone()),
        }));

        // Tile window 501 to a completely different frame (> 8px delta from launch_frame!).
        engine.dispatch_show_and_move(
            1,
            vec![WindowShowMoveOp {
                handle: h1,
                tx_gen: 1,
                topology_epoch: 1,
                unhide: false,
                target_rect: tiled_frame,
                is_floating: false,
                is_native_fullscreen: false,
                cross_dpi_move: false,
            }],
        );
        if let Ok(mut g) = events.lock() {
            g.clear();
        }

        // Switch native tab at `tiled_frame`: MUST reject mismatched `active_main_wid = Some(999)`
        // and succeed with corroborated `active_main_wid = Some(502)` (`Review #1 #2`)!
        let obs = vec![ObservedTabWindow {
            cg_window_id: 502,
            fingerprint: fp,
            title: "Tab 2".to_owned(),
            frame: Some(tiled_frame),
        }];
        assert!(!engine.on_main_window_changed_with_active(pid, &obs, Some(999)));
        assert!(engine.on_main_window_changed_with_active(pid, &obs, Some(502)));

        let remapped = events.lock().is_ok_and(|g| {
            g.iter().any(|ev| {
                matches!(
                    ev,
                    PlatformEvent::WindowHandleRemapped {
                        old_handle,
                        new_handle,
                        ..
                    } if *old_handle == h1 && *new_handle == h2
                )
            })
        });
        assert!(
            remapped,
            "expected WindowHandleRemapped after tiling + native tab switch"
        );
    }

    #[test]
    fn stopped_worker_liveness_predicate_blocks_zombie_registration_and_double_termination_is_idempotent()
     {
        let TestEngineHarness {
            driver,
            events,
            engine,
            ..
        } = setup_test_engine();
        let pid = 74420u32;

        // 1. Stopped worker (`is_alive == false`) MUST NOT register into `handle_to_pid`
        //    or emit `MacWindowCreated`.
        let dead_outcome = engine.on_window_discovered_detailed_if_alive(
            DiscoveredMacOsWindow {
                pid,
                app_id: "com.valvesoftware.steam.helper".to_owned(),
                app_name: "Steam Helper".to_owned(),
                title: "Shutdown".to_owned(),
                frame: Rect::new(30, 39, 1770, 1129),
                app_is_hidden: false,
                snapshot: standard_snapshot(2614, "com.valvesoftware.steam.helper"),
                tab_fingerprint: None,
            },
            &|| false,
        );
        assert_eq!(dead_outcome, MacOsDiscoveryOutcome::Ignored);
        assert!(!engine.is_window_tracked(PlatformWindowHandle(2614)));

        // 2. Stopped worker while left mouse is held MUST NOT insert into `deferred_stage0`.
        driver.left_mouse_down.store(true, Ordering::SeqCst);
        let dead_deferred = engine.on_window_discovered_detailed_if_alive(
            DiscoveredMacOsWindow {
                pid,
                app_id: "com.valvesoftware.steam.helper".to_owned(),
                app_name: "Steam Helper".to_owned(),
                title: "Steam".to_owned(),
                frame: Rect::new(60, 39, 1740, 1129),
                app_is_hidden: false,
                snapshot: standard_snapshot(2602, "com.valvesoftware.steam.helper"),
                tab_fingerprint: None,
            },
            &|| false,
        );
        assert_eq!(dead_deferred, MacOsDiscoveryOutcome::Ignored);
        assert_eq!(engine.on_left_mouse_up(), 0);
        driver.left_mouse_down.store(false, Ordering::SeqCst);

        // 3. Stopped worker on deferred-window flush MUST NOT register.
        assert!(!engine.register_deferred_window_on_worker_if_alive(
            PendingMacOsWindow {
                created: true,
                window: DiscoveredMacOsWindow {
                    pid,
                    app_id: "com.valvesoftware.steam.helper".to_owned(),
                    app_name: "Steam Helper".to_owned(),
                    title: "Steam".to_owned(),
                    frame: Rect::new(60, 39, 1740, 1129),
                    app_is_hidden: false,
                    snapshot: standard_snapshot(2602, "com.valvesoftware.steam.helper"),
                    tab_fingerprint: None,
                }
            },
            &|| false,
        ));
        assert!(!engine.is_window_tracked(PlatformWindowHandle(2602)));

        // 4. Register two live Steam Helper windows, then invoke `on_app_terminated` twice
        //    (simulating both kernel `NOTE_EXIT` and `NSWorkspaceDidTerminateApplicationNotification`):
        //    each handle must emit `WindowDestroyed` exactly once.
        for (wid, title) in [(2602u32, "Steam"), (2614u32, "Shutdown")] {
            assert_eq!(
                engine.on_window_discovered_detailed_if_alive(
                    DiscoveredMacOsWindow {
                        pid,
                        app_id: "com.valvesoftware.steam.helper".to_owned(),
                        app_name: "Steam Helper".to_owned(),
                        title: title.to_owned(),
                        frame: Rect::new(30, 39, 1770, 1129),
                        app_is_hidden: false,
                        snapshot: standard_snapshot(wid, "com.valvesoftware.steam.helper"),
                        tab_fingerprint: None,
                    },
                    &|| true,
                ),
                MacOsDiscoveryOutcome::Registered
            );
        }
        if let Ok(mut g) = events.lock() {
            g.clear();
        }
        engine.on_app_terminated(pid);
        engine.on_app_terminated(pid);
        assert!(!engine.is_window_tracked(PlatformWindowHandle(2602)));
        assert!(!engine.is_window_tracked(PlatformWindowHandle(2614)));
        let destroyed: Vec<PlatformWindowHandle> = events
            .lock()
            .map(|g| {
                g.iter()
                    .filter_map(|ev| match ev {
                        PlatformEvent::WindowDestroyed { handle, .. } => Some(*handle),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            destroyed,
            vec![PlatformWindowHandle(2602), PlatformWindowHandle(2614)]
        );
    }

    #[test]
    fn concurrent_discovery_and_termination_never_inverts_events_or_leaks_zombie() {
        for iter in 0u32..32 {
            let TestEngineHarness { events, engine, .. } = setup_test_engine();
            let engine = Arc::new(engine);
            let pid = 80_000 + iter;
            let wid = 90_000 + iter;
            let handle = PlatformWindowHandle(u64::from(wid));
            let stop_requested = Arc::new(AtomicBool::new(false));
            let barrier = Arc::new(std::sync::Barrier::new(2));

            let e1 = Arc::clone(&engine);
            let s1 = Arc::clone(&stop_requested);
            let b1 = Arc::clone(&barrier);
            let t_discover = std::thread::spawn(move || {
                b1.wait();
                let _ = e1.on_window_observed_if_alive(
                    PendingMacOsWindow {
                        created: iter % 2 == 0,
                        window: DiscoveredMacOsWindow {
                            pid,
                            app_id: "com.valvesoftware.steam.helper".to_owned(),
                            app_name: "Steam Helper".to_owned(),
                            title: "Steam".to_owned(),
                            frame: Rect::new(30, 39, 1770, 1129),
                            app_is_hidden: false,
                            snapshot: standard_snapshot(wid, "com.valvesoftware.steam.helper"),
                            tab_fingerprint: None,
                        },
                    },
                    &|| !s1.load(Ordering::Acquire),
                );
            });

            let e2 = Arc::clone(&engine);
            let s2 = Arc::clone(&stop_requested);
            let b2 = Arc::clone(&barrier);
            let t_term = std::thread::spawn(move || {
                b2.wait();
                s2.store(true, Ordering::SeqCst);
                e2.on_app_terminated(pid);
            });

            assert!(t_discover.join().is_ok());
            assert!(t_term.join().is_ok());

            assert!(
                !engine.is_window_tracked(handle),
                "iter {iter}: terminated PID must never leave a zombie handle tracked"
            );
            let log = events.lock().map(|g| g.clone()).unwrap_or_default();
            let created_idx = log.iter().position(|ev| {
                matches!(ev, PlatformEvent::MacWindowCreated { info, .. }
                    | PlatformEvent::MacWindowDiscovered { info, .. } if info.handle == handle)
            });
            let destroyed_idx = log.iter().position(
                |ev| matches!(ev, PlatformEvent::WindowDestroyed { handle: h, .. } if *h == handle),
            );
            if let Some(c_idx) = created_idx {
                let d_idx = destroyed_idx.unwrap_or(0);
                assert!(
                    destroyed_idx.is_some() && d_idx > c_idx,
                    "iter {iter}: registration at {c_idx} must be followed by WindowDestroyed (got {destroyed_idx:?})"
                );
            } else {
                assert!(
                    destroyed_idx.is_none(),
                    "iter {iter}: WindowDestroyed without registration"
                );
            }
        }
    }
}
