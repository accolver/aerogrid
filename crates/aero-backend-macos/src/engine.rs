//! Complete pure-Rust macOS `PlatformBackend` engine (`TDD.md §7`, `C2`, `C3`, `H1`–`H8`, `M1`, `M3`).
//!
//! Wires [`WorkerMailbox`], [`EuiSessionState`], [`WindowLayerCache`], [`NativeTabTracker`],
//! [`corner`], [`keymap`], [`recovery`], and [`aero_classify::macos`] behind an abstract
//! [`MacOsSystemDriver`] trait so the entire macOS state machine compiles and runs full L4
//! adversarial tests across Linux, macOS, and Windows while Slice 2B plugs thin `objc2` FFI
//! directly behind [`MacOsSystemDriver`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aero_classify::WindowDecision;
use aero_classify::macos::{
    KnownBundleId, LOCK_SCREEN_BUNDLE_ID, MacosAxSnapshot, MacosHiddenAppPolicy,
    MacosNativeWindowState, MacosWindowLevel, classify_macos_window_full,
};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, Clock, CommandToken, CompiledKeymap, FocusOp, MonitorInfo,
    PlatformBackend, PlatformError, PlatformEvent, PlatformWindowHandle, Point, RecoveryEntry,
    Rect, RestoreSummary, RpcPayload, SimInstant, Size, VolumeOp, WindowCreationInfo, WindowHideOp,
    WindowShowMoveOp,
};

use crate::corner::{RawMacOsDisplay, normalize_macos_monitors, plan_macos_corner_park_position};
use crate::eui::{
    AxCallResult, AxErrorCode, AxErrorDisposition, AxFrameOps, AxGeometryExecOutcome,
    EuiSessionState, classify_ax_error,
};
use crate::keymap::{CarbonHotkeySpec, compile_carbon_keymap, format_register_hotkey_error};
use crate::layer_cache::{LayerCacheProbe, WindowLayerCache};
use crate::mailbox::{WorkerControlOp, WorkerMailbox};
use crate::recovery::{MacOsRecoveryDecision, MacOsRecoveryMonitor, decide_macos_recovery_action};
use crate::tabs::{NativeTabTracker, ObservedTabWindow};

/// Callback invoked by [`MacOsEngine`] to deliver [`PlatformEvent`]s into Lane 1 of the Brain actor.
pub type MacOsEventSink = Arc<dyn Fn(PlatformEvent) + Send + Sync>;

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
    fn ax_unsubscribe_window(&self, pid: u32, handle: PlatformWindowHandle);
    fn ax_subscribe_window(&self, pid: u32, handle: PlatformWindowHandle);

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
    handle_to_pid: BTreeMap<PlatformWindowHandle, u32>,
    deferred_stage0: BTreeMap<u32, DiscoveredMacOsWindow>,
    last_known_native_focused: Option<PlatformWindowHandle>,
}

/// Pure-Rust macOS `PlatformBackend` engine (`TDD.md §7`).
pub struct MacOsEngine<D: MacOsSystemDriver> {
    driver: Arc<D>,
    clock: Arc<dyn Clock>,
    event_sink: MacOsEventSink,
    cfg: MacOsEngineConfig,
    latest_focus_gen: Arc<AtomicU64>,
    current_keymap_gen: AtomicU64,
    current_topology_epoch: AtomicU64,
    max_seen_plan_epoch: AtomicU64,
    layer_cache: Mutex<WindowLayerCache>,
    state: Mutex<MacOsEngineState>,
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
        Self {
            driver,
            clock,
            event_sink,
            cfg,
            latest_focus_gen: Arc::new(AtomicU64::new(0)),
            current_keymap_gen: AtomicU64::new(0),
            current_topology_epoch: AtomicU64::new(1),
            max_seen_plan_epoch: AtomicU64::new(1),
            layer_cache: Mutex::new(WindowLayerCache::new()),
            state: Mutex::new(MacOsEngineState {
                monitors: initial_monitors,
                workers: BTreeMap::new(),
                handle_to_pid: BTreeMap::new(),
                deferred_stage0: BTreeMap::new(),
                last_known_native_focused: None,
            }),
        }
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

    /// Registers a newly discovered macOS window through the full 5-stage pipeline (`TDD.md §7.3.1`):
    /// - Stage 0: defers registration while left mouse button is down (tab drag-out race `#1001`).
    /// - Stage 1: filters `self_pid`, `com.apple.loginwindow`, and `cg_window_id == 0`.
    /// - Stage 2: looks up `CGWindowLayer` via the 2 s TTL [`WindowLayerCache`] without holding locks
    ///   across `cg_window_layer_snapshot` (`H2`, `H3`).
    /// - Stages 3–5: classifies via [`classify_macos_window_full`] and emits `WindowCreated`.
    pub fn on_window_discovered(&self, mut win: DiscoveredMacOsWindow) -> bool {
        let cg_wid = win.snapshot.cg_window_id;
        if win.pid == self.cfg.self_pid || win.app_id == LOCK_SCREEN_BUNDLE_ID || cg_wid == 0 {
            return false;
        }

        if self.driver.is_left_mouse_button_down() {
            if let Ok(mut st) = self.state.lock() {
                if !st.deferred_stage0.contains_key(&cg_wid)
                    && st.deferred_stage0.len() >= MAX_DEFERRED_STAGE0
                {
                    let _ = st.deferred_stage0.pop_first();
                }
                st.deferred_stage0.insert(cg_wid, win);
            }
            return false;
        }

        self.register_window_now(&mut win)
    }

    /// Flushes any Stage-0 windows deferred while the left mouse button was held (`#1001`).
    pub fn on_left_mouse_up(&self) -> usize {
        let pending: Vec<DiscoveredMacOsWindow> = {
            let Ok(mut st) = self.state.lock() else {
                return 0;
            };
            std::mem::take(&mut st.deferred_stage0)
                .into_values()
                .collect()
        };
        let mut registered = 0usize;
        for mut win in pending {
            if self.register_window_now(&mut win) {
                registered += 1;
            }
        }
        registered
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

    fn register_window_now(&self, win: &mut DiscoveredMacOsWindow) -> bool {
        let now = self.clock.now();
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

        let Ok(classification) = classify_macos_window_full(
            &win.snapshot,
            win.app_is_hidden,
            self.cfg.hidden_app_policy,
        ) else {
            return false;
        };
        if matches!(
            classification.base_decision,
            WindowDecision::Ignore | WindowDecision::Popup
        ) {
            return false;
        }

        let handle = PlatformWindowHandle(u64::from(cg_wid));
        let process_start_time = self.driver.process_start_time_us(win.pid).unwrap_or(0);
        let worker = {
            let Ok(mut st) = self.state.lock() else {
                return false;
            };
            st.handle_to_pid.insert(handle, win.pid);
            let w = st
                .workers
                .entry(win.pid)
                .or_insert_with(|| Arc::new(PidWorker::new(self.cfg.experimental_native_tabs)));
            Arc::clone(w)
        };
        if let Ok(mut wins) = worker.windows.lock() {
            wins.insert(handle);
        }
        if let Some(fp) = win.tab_fingerprint.clone() {
            if let Ok(mut tabs) = worker.tabs.lock() {
                tabs.track_window(ObservedTabWindow {
                    cg_window_id: cg_wid,
                    fingerprint: fp,
                    title: win.title.clone(),
                });
            }
        }
        self.driver.ax_subscribe_window(win.pid, handle);

        let info = WindowCreationInfo {
            handle,
            pid: win.pid,
            process_start_time,
            app_id: win.app_id.clone(),
            app_name: win.app_name.clone(),
            title: win.title.clone(),
            frame: win.frame,
            is_floating_default: matches!(classification.base_decision, WindowDecision::Float),
            is_native_fullscreen: matches!(
                classification.native_state,
                MacosNativeWindowState::NativeFullscreen
            ),
            is_minimized: matches!(
                classification.native_state,
                MacosNativeWindowState::NativeMinimized
            ),
        };
        (self.event_sink)(PlatformEvent::WindowCreated { info, at: now });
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
            let was_registered = st.handle_to_pid.remove(&handle).is_some();
            if st.last_known_native_focused == Some(handle) {
                st.last_known_native_focused = None;
            }
            let w = st.workers.get(&pid).cloned();
            (removed_deferred && !was_registered, w)
        };
        if let Some(wid) = wid_u32 {
            if let Ok(mut cache) = self.layer_cache.lock() {
                cache.on_window_destroyed(wid);
            }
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
            if let Some(wid) = wid_u32 {
                if let Ok(mut tabs) = worker.tabs.lock() {
                    tabs.remove_window(wid);
                }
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
            tabs.reconcile_main_window_changed(curr_windows, &mut mb, |_| {}, |_| {})
        };
        let Some(remap) = outcome else {
            return false;
        };

        if let Ok(mut wins) = worker.windows.lock() {
            wins.remove(&remap.old_handle);
            wins.insert(remap.new_handle);
        }
        if let Ok(mut st) = self.state.lock() {
            st.handle_to_pid.remove(&remap.old_handle);
            st.handle_to_pid.insert(remap.new_handle, pid);
            if st.last_known_native_focused == Some(remap.old_handle) {
                st.last_known_native_focused = Some(remap.new_handle);
            }
        }

        // AX observers bind per `AXUIElementRef`: unsubscribe old and subscribe new strictly
        // outside all locks (`H3`, `H5`).
        self.driver.ax_unsubscribe_window(pid, remap.old_handle);
        self.driver.ax_subscribe_window(pid, remap.new_handle);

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
        true
    }

    /// Handles Carbon hotkey callback, dropping stale callbacks from superseded modes via `keymap_gen` (`H7`).
    pub fn on_carbon_hotkey_fired(&self, binding_id: u32, keymap_gen: u64) -> bool {
        if keymap_gen != self.current_keymap_gen.load(Ordering::SeqCst) {
            return false;
        }
        (self.event_sink)(PlatformEvent::HotkeyTriggered {
            binding_id,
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
            if let Ok(mut eui) = worker.eui.lock() {
                if eui.needs_restore() {
                    let mut ax_ops = DriverPidAxOps {
                        driver: self.driver.as_ref(),
                        pid,
                    };
                    let _ = eui.maybe_restore(&mut ax_ops, now, force);
                }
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

    fn drain_pid_worker(&self, pid: u32) {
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
        if let Some(focus) = batch.focus {
            self.exec_pid_focus(pid, focus);
        }

        // 4. Bucket 2 (Hide) — position-only corner park under the same per-PID batch EUI guard (`H6`).
        for hide in batch.hides {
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
            let Some(park_pos) = hide.park_position else {
                continue;
            };
            let exec = self.exec_pid_hide(pid, &worker, hide.handle, hide.tx_gen, park_pos);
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
        let wid_u32 = u32::try_from(op.handle.0).ok();
        if let Some(wid) = wid_u32 {
            if let Ok(mut tabs) = worker.tabs.lock() {
                tabs.set_in_flight_set_frame(wid, true);
            }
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
        if let Some(wid) = wid_u32 {
            if let Ok(mut tabs) = worker.tabs.lock() {
                tabs.set_in_flight_set_frame(wid, false);
            }
        }
        res
    }

    fn exec_pid_hide(
        &self,
        pid: u32,
        worker: &PidWorker,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        park_pos: Point,
    ) -> AxGeometryExecOutcome {
        let now = self.clock.now();
        let Ok(mut eui) = worker.eui.lock() else {
            return AxGeometryExecOutcome::TransientFailure;
        };
        let mut ax_ops = DriverPidAxOps {
            driver: self.driver.as_ref(),
            pid,
        };
        eui.apply_corner_hide(&mut ax_ops, handle, tx_gen, park_pos, now)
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
        let focus_gen = focus.focus_gen;
        // Check 3: driver invokes `still_current()` on Main Thread right before `activateWithOptions` (`H7`).
        let activated = self.driver.activate_app_on_main_thread(
            pid,
            focus_gen,
            Box::new(move || latest_ref.load(Ordering::SeqCst) == focus_gen),
        );
        if activated {
            (self.event_sink)(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied {
                    focus_gen,
                    target: Some(handle),
                },
                at: self.clock.now(),
            });
        }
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
                (self.event_sink)(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::WindowTitles(entries)),
                    at: self.clock.now(),
                });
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
            WorkerControlOp::Close { .. } | WorkerControlOp::RestoreBatch { .. } => {}
        }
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

    fn plan_corner_park_position(
        &self,
        monitor: &MonitorInfo,
        all_monitors: &[MonitorInfo],
        window_size: Size,
        app_id: &str,
    ) -> Option<Point> {
        Some(plan_macos_corner_park_position(
            monitor,
            all_monitors,
            window_size,
            app_id,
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
            self.drain_pid_worker(pid);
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
            if let Some(f) = focus {
                if let Some(target_h) = f.target {
                    if let Some(&pid) = st.handle_to_pid.get(&target_h) {
                        let worker = Arc::clone(st.workers.entry(pid).or_insert_with(|| {
                            Arc::new(PidWorker::new(self.cfg.experimental_native_tabs))
                        }));
                        routed_focus = Some((pid, worker, f));
                    } else {
                        gone_events.push((target_h, 0));
                    }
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
        if let Some((pid, worker, f)) = routed_focus {
            if worker.mailbox.lock().is_ok_and(|mut mb| mb.push_focus(f)) {
                touched_pids.insert(pid);
            }
        }
        for (pid, worker, hide) in routed_hides {
            if worker.mailbox.lock().is_ok_and(|mut mb| mb.push_hide(hide)) {
                touched_pids.insert(pid);
            }
        }

        for pid in touched_pids {
            self.drain_pid_worker(pid);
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
        let specs = compile_carbon_keymap(&keymap, keymap_gen);
        let macos_ver = self.driver.macos_version();
        let failed = self.driver.replace_carbon_hotkeys(&specs);
        let warnings: Vec<String> = failed
            .into_iter()
            .map(|(spec, status)| {
                format_register_hotkey_error(&spec.raw_notation, spec.modifiers, status, macos_ver)
            })
            .collect();
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::BindingsApplied {
                mode: mode.to_owned(),
                warnings,
            }),
            at: self.clock.now(),
        });
    }

    fn request_full_refresh(&self, epoch: u64) {
        if let Ok(mut cache) = self.layer_cache.lock() {
            cache.invalidate_all();
        }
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
            return;
        };
        let overflowed = worker.mailbox.lock().is_ok_and(|mut mb| {
            mb.push_control(WorkerControlOp::Close {
                token,
                handle,
                quit_if_last,
            })
            .is_err()
        });
        if overflowed {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::Timeout),
                at: self.clock.now(),
            });
            return;
        }
        self.drain_pid_worker(pid);
    }

    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>) {
        // Route single-PID title requests directly through the owning PID's control mailbox (`H3`).
        let mut unique_pids: BTreeSet<u32> = BTreeSet::new();
        let mut all_known = !handles.is_empty();
        for &h in &handles {
            if let Some(pid) = self.pid_for_handle(h) {
                unique_pids.insert(pid);
            } else {
                all_known = false;
            }
        }
        if all_known && unique_pids.len() == 1 {
            if let Some(&pid) = unique_pids.iter().next() {
                if let Some(worker) = self.get_or_create_worker(pid) {
                    let overflowed = worker.mailbox.lock().is_ok_and(|mut mb| {
                        mb.push_control(WorkerControlOp::FetchTitles { token, handles })
                            .is_err()
                    });
                    if overflowed {
                        (self.event_sink)(PlatformEvent::RpcResult {
                            token,
                            result: Err(PlatformError::Timeout),
                            at: self.clock.now(),
                        });
                        return;
                    }
                    self.drain_pid_worker(pid);
                    return;
                }
            }
        }

        // Multi-PID or partially unknown handles: fetch per owning PID without holding global locks.
        let mut results = Vec::with_capacity(handles.len());
        for handle in handles {
            let title = self.pid_for_handle(handle).and_then(|pid| {
                self.driver
                    .ax_fetch_window_title(pid, handle)
                    .value
                    .ok()
                    .flatten()
            });
            results.push((handle, title));
        }
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::WindowTitles(results)),
            at: self.clock.now(),
        });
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
            return;
        };
        let overflowed = worker.mailbox.lock().is_ok_and(|mut mb| {
            mb.push_control(WorkerControlOp::DumpDebug { token, handle })
                .is_err()
        });
        if overflowed {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::Timeout),
                at: self.clock.now(),
            });
            return;
        }
        self.drain_pid_worker(pid);
    }

    fn query_pointer_position_async(&self, token: CommandToken) {
        let res = self
            .driver
            .query_pointer_position()
            .map(RpcPayload::PointerPosition);
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: res,
            at: self.clock.now(),
        });
    }

    fn adjust_volume_async(&self, token: CommandToken, op: VolumeOp) {
        let res = self
            .driver
            .adjust_volume(op)
            .map(|(percent, muted)| RpcPayload::VolumeAdjusted { percent, muted });
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: res,
            at: self.clock.now(),
        });
    }

    fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
        let res = self
            .driver
            .set_login_item(enabled)
            .map(|enabled| RpcPayload::LoginItemUpdated { enabled });
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: res,
            at: self.clock.now(),
        });
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        timeout: Duration,
    ) -> RestoreSummary {
        let deadline = Instant::now() + timeout;
        let monitors: Vec<MacOsRecoveryMonitor> = self
            .state
            .lock()
            .map(|st| {
                st.monitors
                    .iter()
                    .map(|m| MacOsRecoveryMonitor {
                        display_id: m.id.clone(),
                        rect: m.work_area,
                        is_visible_work_area: true,
                    })
                    .collect()
            })
            .unwrap_or_default();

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
            if deadline_exceeded {
                for rem in pid_entries {
                    if rem.process_start_time != 0 && live_start == Some(rem.process_start_time) {
                        summary.failed += 1;
                    }
                }
                continue;
            }

            let Some(worker) = self.get_or_create_worker(pid) else {
                continue;
            };
            let mut eui_started = false;
            let mut ax_ops = DriverPidAxOps {
                driver: self.driver.as_ref(),
                pid,
            };

            for (idx, entry) in pid_entries.iter().enumerate() {
                // Verify anti-PID-recycling start time STRICTLY BEFORE any AX IPC (`M1`).
                if entry.process_start_time == 0 || live_start != Some(entry.process_start_time) {
                    continue;
                }
                if Instant::now() >= deadline {
                    deadline_exceeded = true;
                    for rem in &pid_entries[idx..] {
                        if rem.process_start_time != 0 && live_start == Some(rem.process_start_time)
                        {
                            summary.failed += 1;
                        }
                    }
                    break;
                }

                let frame_res = self.driver.ax_get_window_frame(pid, entry.handle);
                let live_frame = match frame_res.value {
                    Ok(rect) => rect,
                    Err(AxErrorCode::InvalidUIElement) => continue,
                    Err(_) => {
                        summary.failed += 1;
                        continue;
                    }
                };

                if let MacOsRecoveryDecision::RestoreTo(target_rect) =
                    decide_macos_recovery_action(entry, live_start, live_frame, &monitors)
                {
                    let now = self.clock.now();
                    let exec = if let Ok(mut eui) = worker.eui.lock() {
                        if !eui_started {
                            eui.begin_frame_batch(&mut ax_ops, now);
                            eui_started = true;
                        }
                        eui.apply_size_pos_size(&mut ax_ops, entry.handle, 0, target_rect, now)
                    } else {
                        AxGeometryExecOutcome::TransientFailure
                    };
                    match exec {
                        AxGeometryExecOutcome::Apply(
                            ApplyOutcome::Applied { .. } | ApplyOutcome::Clamped { .. },
                        ) => summary.restored += 1,
                        AxGeometryExecOutcome::Apply(ApplyOutcome::WindowGone { .. }) => {}
                        _ => summary.failed += 1,
                    }
                }
            }

            if eui_started {
                if let Ok(mut eui) = worker.eui.lock() {
                    let _ = eui.maybe_restore(&mut ax_ops, self.clock.now(), true);
                }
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
        left_mouse_down: AtomicBool,
        layers: Mutex<Vec<(u32, i32)>>,
        frames: Mutex<BTreeMap<PlatformWindowHandle, Rect>>,
        eui: Mutex<BTreeMap<u32, bool>>,
        activations: Mutex<Vec<(u32, u64)>>,
        hotkey_failures: Mutex<Vec<(u32, i32)>>,
        start_times: Mutex<BTreeMap<u32, u64>>,
        fail_eui_restore_once: AtomicBool,
    }

    impl SimMacOsDriver {
        fn new() -> Self {
            Self {
                left_mouse_down: AtomicBool::new(false),
                layers: Mutex::new(Vec::new()),
                frames: Mutex::new(BTreeMap::new()),
                eui: Mutex::new(BTreeMap::new()),
                activations: Mutex::new(Vec::new()),
                hotkey_failures: Mutex::new(Vec::new()),
                start_times: Mutex::new(BTreeMap::new()),
                fail_eui_restore_once: AtomicBool::new(false),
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
        fn process_start_time_us(&self, pid: u32) -> Option<u64> {
            self.start_times
                .lock()
                .ok()
                .and_then(|g| g.get(&pid).copied())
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
            clock,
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
            events,
            initial_monitors,
            engine,
        }
    }

    #[test]
    fn engine_enforces_stage0_deferral_zoom_park_hotkey_gen_and_desktop_focus() {
        let TestEngineHarness {
            driver,
            events,
            initial_monitors,
            engine,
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
                ZOOM_BUNDLE_ID
            ),
            Some(Point::new(1920, 1080))
        );

        // 3. Hotkey generation cookie drops stale mode callbacks & surfaces Sequoia -9868 warning (`H7`).
        if let Ok(mut g) = driver.hotkey_failures.lock() {
            g.push((1, crate::keymap::OSSTATUS_EVENT_INTERNAL_ERR));
        }
        engine.set_active_bindings_async(
            CommandToken(1),
            "main",
            Arc::new(CompiledKeymap {
                mode: "main".to_owned(),
                bindings: vec![CompiledBinding {
                    id: 1,
                    raw_notation: "alt-h".to_owned(),
                    modifiers: KeyModifiers::ALT,
                    logical_key: LogicalKey("h".to_owned()),
                    ansi_physical_key: PhysicalKey::H,
                    repeatable: false,
                }],
            }),
        );
        // Stale keymap_gen 0 rejected; live keymap_gen 1 accepted.
        assert!(!engine.on_carbon_hotkey_fired(1, 0));
        assert!(engine.on_carbon_hotkey_fired(1, 1));

        // 4. Desktop focus (`target: None`) immediately emits `FocusApplied { target: None }` (`H7`).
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
            }]
        ));
        // Now `last_known_native_focused` is `Some(502)`, so re-focusing `Some(501)` is NOT dropped!
        assert!(engine.on_native_focus_changed(Some(PlatformWindowHandle(501)), false));
        // Destroying `501` clears `last_known_native_focused`, so a later `Some(501)` is NOT dropped!
        engine.on_window_destroyed(600, PlatformWindowHandle(501));
        assert!(engine.on_native_focus_changed(Some(PlatformWindowHandle(501)), false));
    }
}
