#![allow(unsafe_code)]

//! macOS OS Main Thread runtime (`NSApplication::run`), GCD signal sources, `NSScreen` /
//! `NSWorkspace` / `NSDistributedNotificationCenter` / `NSEvent` observers, and `--recover-only`
//! WAL recovery entrypoint (`TDD.md §7, §10.2`, `C1`–`C4`, `H1`–`H6`, `M3`, `M4`).
//!
//! Hard invariants enforced here:
//! - Strictly uses `NSScreen::screens(mtm)` (NEVER `NSScreen::mainScreen`, `AGENTS.md §4`).
//! - Uses GCD `DISPATCH_SOURCE_TYPE_SIGNAL` on Main Queue for `SIGTERM`/`SIGINT` (zero POSIX
//!   signal-handler UB, `AGENTS.md §4`, `C4`).
//! - Clean 6-step shutdown (`C4`) executes off Main Queue on a dedicated `"macos-shutdown"` thread
//!   so Main Queue remains responsive for observer/Carbon teardown and wakes `NSApp::run()` via a
//!   synthetic `NSEventType::ApplicationDefined` event (`H2`).
//! - Every `RcBlock` wraps its body in `std::panic::catch_unwind` (`AGENTS.md §5.1`).
//! - Every observer token is retained and removed before `NSApplication::run()` returns (`H2`).

use std::cell::RefCell;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use aero_classify::macos::{LOCK_SCREEN_BUNDLE_ID, MacosActivationPolicy, MacosHiddenAppPolicy};
use aero_platform::{Clock, MonitorInfo, Point, RecoveryEntry, TrayAction, TrayMenuState};
use block2::RcBlock;
use dispatch2::{
    _dispatch_source_type_signal, _dispatch_source_type_timer, DispatchObject, DispatchQoS,
    DispatchQueue, DispatchRetained, DispatchSource, DispatchTime, GlobalQueueIdentifier,
};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy,
    NSApplicationDidChangeScreenParametersNotification, NSEvent, NSEventMask, NSEventModifierFlags,
    NSEventType, NSRunningApplication, NSScreen, NSWindow, NSWindowStyleMask, NSWorkspace,
    NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
    NSWorkspaceDidHideApplicationNotification, NSWorkspaceDidLaunchApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification, NSWorkspaceDidUnhideApplicationNotification,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
    NSWorkspaceSessionDidBecomeActiveNotification, NSWorkspaceSessionDidResignActiveNotification,
};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSNumber,
    NSObjectProtocol, NSPoint, NSProcessInfo, NSRect, NSString, ns_string,
};

use crate::corner::{
    AppKitRect, DockEdge, RawMacOsDisplay, expand_autohide_dock_inset, normalize_macos_monitors,
};
use crate::engine::{HotkeyReplaceDoneCb, MacOsEngine, MacOsEngineConfig, MacOsEventSink};
use crate::keymap::{CarbonHotkeySpec, OSSTATUS_EVENT_INTERNAL_ERR};
use crate::native::audio::CoreAudioVolumeController;
use crate::native::ax::{
    ax_element_hit_test_at_point, cg_fallback_recovery_monitors, configure_system_wide_ax_timeout,
    is_accessibility_trusted, is_left_mouse_button_down, recover_macos_entries_parallel,
};
use crate::native::carbon::CarbonHotkeyManager;
use crate::native::driver::LiveMacOsDriver;
use crate::native::ffi::ignore_termination_signals_for_gcd;
use crate::native::hud::MacOsHudManager;
use crate::native::login_item::LoginItemManager;
use crate::native::secure_input::{
    SECURE_INPUT_ACTIVE_POLL, SecureInputTracker, SecureInputUpdate,
};
use crate::native::tray::{MacOsTrayManager, ProbeGate, run_post_restore_tcc_reset};
use crate::native::worker::{AppMetadata, PidWorkerEngineCallbacks, PidWorkerPool};
use crate::recovery::{MacOsRecoveryMonitor, MacOsRecoveryOutcome};

/// Startup parameters passed from `aero-daemon` into [`run_macos_main_loop`].
pub struct MacOsRuntimeStart {
    pub self_pid: u32,
    pub experimental_native_tabs: bool,
    pub hidden_app_policy: MacosHiddenAppPolicy,
    pub clock: Arc<dyn Clock>,
    pub event_sink: MacOsEventSink,
}

impl std::fmt::Debug for MacOsRuntimeStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacOsRuntimeStart")
            .field("self_pid", &self.self_pid)
            .field("experimental_native_tabs", &self.experimental_native_tabs)
            .field("hidden_app_policy", &self.hidden_app_policy)
            .finish_non_exhaustive()
    }
}

/// Live handles provided to `aero-daemon` once `NSApplication` and [`MacOsEngine`] are initialized.
pub struct MacOsLiveHandle {
    pub engine: Arc<MacOsEngine<LiveMacOsDriver>>,
    pub initial_monitors: Vec<MonitorInfo>,
    /// Triggers the exact same clean 6-step `C4` shutdown path as `SIGTERM`/`SIGINT`.
    pub request_shutdown: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for MacOsLiveHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacOsLiveHandle")
            .field("initial_monitors", &self.initial_monitors.len())
            .finish_non_exhaustive()
    }
}

/// Read recovery state only after joining all AX writers.
pub type ShutdownSnapshot = Box<dyn FnOnce() -> Vec<RecoveryEntry> + Send>;

/// Lifecycle & clean-shutdown hooks returned by `aero-daemon`'s `on_ready` callback to execute
/// race-free startup and `C4` Steps 1–6 (`H1`).
pub struct MacOsShutdownHooks {
    /// Invoked strictly AFTER `hooks_slot` is populated and GCD signal sources are installed so
    /// IPC / programmatic shutdown can NEVER observe an empty `hooks_slot` (`H1`).
    pub start_serving: Box<dyn FnOnce() + Send>,
    /// Steps 1–3 (`C4`): stops IPC server, stops Brain via `stop_actor_without_restore()`,
    /// awaits `PlanCoordinator::wait_in_flight_idle()`, and returns a callback for the post-join WAL snapshot.
    pub quiesce_daemon: Box<dyn FnOnce() -> ShutdownSnapshot + Send>,
    /// Step 6 (`C4`): receives the SINGLE bounded restore pass's [`MacOsRecoveryOutcome`], removes
    /// WAL and emits `b'C'` watchdog sentinel ONLY iff `outcome.all_restored()`, drops socket lock,
    /// and shuts down the Tokio runtime thread cleanly.
    pub finalize_after_restore: Box<dyn FnOnce(MacOsRecoveryOutcome) + Send>,
}

struct ActiveShutdownHooks {
    quiesce_daemon: Box<dyn FnOnce() -> ShutdownSnapshot + Send>,
    finalize_after_restore: Box<dyn FnOnce(MacOsRecoveryOutcome) + Send>,
}

impl std::fmt::Debug for MacOsShutdownHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacOsShutdownHooks").finish_non_exhaustive()
    }
}

/// Main-Thread-confined state (Carbon hotkeys, observer tokens, mouse monitors, timers)
/// cleaned up during shutdown (`H2`, `H3`, `C6`).
///
/// Kept in a sibling `thread_local!` separate from `HUD_MANAGER`, `TRAY_MANAGER`, and
/// `SECURE_INPUT_STATE` so no `RefCell` borrow is EVER held across an `AppKit` callout (`C3`).
struct MainThreadState {
    carbon: Option<CarbonHotkeyManager>,
    workspace_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    distributed_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    default_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    mouse_down_monitor: Option<Retained<AnyObject>>,
    mouse_up_monitor: Option<Retained<AnyObject>>,
    mouse_moved_monitor: Option<Retained<AnyObject>>,
    sigterm_source: Option<DispatchRetained<DispatchSource>>,
    sigint_source: Option<DispatchRetained<DispatchSource>>,
    secure_input_timer: Option<DispatchRetained<DispatchSource>>,
}

impl MainThreadState {
    fn teardown_all(&mut self) {
        if let Some(src) = self.sigterm_source.take() {
            src.cancel();
        }
        if let Some(src) = self.sigint_source.take() {
            src.cancel();
        }
        if let Some(timer) = self.secure_input_timer.take() {
            timer.cancel();
        }
        if let Some(mut carbon) = self.carbon.take() {
            carbon.shutdown();
        }
        for mon in [
            self.mouse_down_monitor.take(),
            self.mouse_up_monitor.take(),
            self.mouse_moved_monitor.take(),
        ]
        .into_iter()
        .flatten()
        {
            // SAFETY: `mon` was returned by `NSEvent::addGlobalMonitorForEventsMatchingMask_handler`
            // and is removed on the macOS Main Thread (`H2`).
            unsafe {
                NSEvent::removeMonitor(&mon);
            }
        }
        let ws_nc = NSWorkspace::sharedWorkspace().notificationCenter();
        for tok in self.workspace_tokens.drain(..) {
            // SAFETY: `tok` was returned by `ws_nc.addObserverForName_object_queue_usingBlock`.
            unsafe {
                ws_nc.removeObserver(tok.as_ref());
            }
        }
        let dist_nc = NSDistributedNotificationCenter::defaultCenter();
        for tok in self.distributed_tokens.drain(..) {
            // SAFETY: `tok` was returned by `dist_nc.addObserverForName_object_queue_usingBlock`.
            unsafe {
                dist_nc.removeObserver(tok.as_ref());
            }
        }
        let def_nc = NSNotificationCenter::defaultCenter();
        for tok in self.default_tokens.drain(..) {
            // SAFETY: `tok` was returned by `def_nc.addObserverForName_object_queue_usingBlock`.
            unsafe {
                def_nc.removeObserver(tok.as_ref());
            }
        }
    }
}

thread_local! {
    static MAIN_THREAD_STATE: RefCell<Option<MainThreadState>> = const { RefCell::new(None) };
    static HUD_MANAGER: RefCell<MacOsHudManager> = const { RefCell::new(MacOsHudManager::new()) };
    static TRAY_MANAGER: RefCell<Option<Rc<MacOsTrayManager>>> = const { RefCell::new(None) };
    static SECURE_INPUT_STATE: RefCell<SecureInputTracker> = RefCell::new(SecureInputTracker::default());
}

// Retain the owner, not the TLS borrow, across AppKit reentry (including Quit).
fn tray_manager() -> Option<Rc<MacOsTrayManager>> {
    TRAY_MANAGER.with(|cell| cell.borrow().clone())
}

fn teardown_all_main_thread_resources() {
    if let Some(tray) = TRAY_MANAGER.with(RefCell::take) {
        tray.teardown();
    }
    if let Some(mut st) = MAIN_THREAD_STATE.with(RefCell::take) {
        st.teardown_all();
    }
    HUD_MANAGER.with(|cell| {
        cell.borrow_mut().teardown();
    });
}

#[must_use]
fn primary_screen_height_from_raw(raw: &[RawMacOsDisplay]) -> f64 {
    raw.iter()
        .find(|d| d.appkit_frame.x.abs() < 0.5 && d.appkit_frame.y.abs() < 0.5)
        .or_else(|| raw.first())
        .map_or(0.0, |d| d.appkit_frame.height)
}

#[must_use]
#[allow(clippy::cast_possible_truncation)]
fn current_mouse_point_top_left(primary_screen_height: &Arc<Mutex<f64>>) -> Point {
    let loc = NSEvent::mouseLocation();
    let h = primary_screen_height.lock().map_or(0.0, |g| *g);
    let x = if loc.x.is_finite() {
        loc.x
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    } else {
        0
    };
    let flipped_y = h - loc.y;
    let y = if flipped_y.is_finite() {
        flipped_y
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    } else {
        0
    };
    Point::new(x, y)
}

#[derive(Default)]
struct FfmProbeState {
    latest_point: Option<(Point, u64)>,
    scheduled: bool,
    last_dispatched_at: Option<Instant>,
    trailing_timer_armed: bool,
}

#[derive(Default)]
struct FfmProbeMailbox {
    gate: Arc<ProbeGate>,
    state: Mutex<FfmProbeState>,
}

const FFM_THROTTLE_WINDOW: Duration = Duration::from_millis(16);

fn spawn_ffm_probe_worker(
    mailbox: &Arc<FfmProbeMailbox>,
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
) {
    let (point, ticket) = {
        let Ok(mut st) = mailbox.state.lock() else {
            return;
        };
        let Some(next) = st
            .latest_point
            .take()
            .filter(|(_, ticket)| mailbox.gate.accepts(*ticket))
        else {
            st.scheduled = false;
            return;
        };
        st.last_dispatched_at = Some(Instant::now());
        next
    };
    let mb = Arc::clone(mailbox);
    let eng = Arc::clone(engine);
    let q = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
        DispatchQoS::UserInteractive,
    ));
    q.exec_async(move || {
        let hit = ax_element_hit_test_at_point(point);
        // Serialize the final check and delivery with presentation, not just the
        // AX query. Keep `scheduled` set until delivery: at most one queued hit.
        DispatchQueue::main().exec_async(move || {
            if mb.gate.accepts(ticket) {
                eng.on_pointer_moved(point, hit);
            }
            spawn_ffm_probe_worker(&mb, &eng);
        });
    });
}

fn schedule_ffm_probe(
    mailbox: &Arc<FfmProbeMailbox>,
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    pt: Point,
    ticket: u64,
) {
    if !mailbox.gate.accepts(ticket) {
        return;
    }
    let now = Instant::now();
    let (dispatch_now, arm_trailing) = {
        let Ok(mut st) = mailbox.state.lock() else {
            return;
        };
        st.latest_point = Some((pt, ticket));
        if st.scheduled {
            (false, None)
        } else if let Some(prev) = st.last_dispatched_at {
            let elapsed = now.saturating_duration_since(prev);
            if elapsed < FFM_THROTTLE_WINDOW {
                if st.trailing_timer_armed {
                    (false, None)
                } else {
                    st.trailing_timer_armed = true;
                    (false, Some(FFM_THROTTLE_WINDOW.saturating_sub(elapsed)))
                }
            } else {
                st.scheduled = true;
                (true, None)
            }
        } else {
            st.scheduled = true;
            (true, None)
        }
    };
    if dispatch_now {
        spawn_ffm_probe_worker(mailbox, engine);
    } else if let Some(delay) = arm_trailing {
        let mb = Arc::clone(mailbox);
        let eng = Arc::clone(engine);
        let when = DispatchTime::NOW.time(i64::try_from(delay.as_nanos()).unwrap_or(16_000_000));
        let _ = DispatchQueue::main().after(when, move || {
            let should_spawn = {
                let Ok(mut st) = mb.state.lock() else {
                    return;
                };
                st.trailing_timer_armed = false;
                if !st.scheduled && st.latest_point.is_some() {
                    st.scheduled = true;
                    true
                } else {
                    false
                }
            };
            if should_spawn {
                spawn_ffm_probe_worker(&mb, &eng);
            }
        });
    }
}

fn reconcile_ffm_monitor_on_main(
    desired: &Arc<AtomicBool>,
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    primary_screen_height: &Arc<Mutex<f64>>,
    ffm_mailbox: &Arc<FfmProbeMailbox>,
) {
    let want = desired.load(Ordering::Acquire);
    let removed = if want {
        let install = MAIN_THREAD_STATE.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|st| st.mouse_moved_monitor.is_none())
        });
        if !install {
            return;
        }
        let eng_ref = Arc::clone(engine);
        let height_ref = Arc::clone(primary_screen_height);
        let mb = Arc::clone(ffm_mailbox);
        let block = RcBlock::new(move |_ev: NonNull<NSEvent>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(ticket) = mb.gate.ticket() else {
                    return;
                };
                if !is_left_mouse_button_down() {
                    let pt = current_mouse_point_top_left(&height_ref);
                    schedule_ffm_probe(&mb, &eng_ref, pt, ticket);
                }
            }));
        });
        let monitor =
            NSEvent::addGlobalMonitorForEventsMatchingMask_handler(NSEventMask::MouseMoved, &block);
        MAIN_THREAD_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut()
                && desired.load(Ordering::Acquire)
                && st.mouse_moved_monitor.is_none()
            {
                st.mouse_moved_monitor = monitor;
                None
            } else {
                monitor
            }
        })
    } else {
        MAIN_THREAD_STATE.with(|cell| cell.borrow_mut().as_mut()?.mouse_moved_monitor.take())
    };
    if let Some(mon) = removed {
        // SAFETY: `mon` was returned by `NSEvent::addGlobalMonitorForEventsMatchingMask_handler`
        // and is removed on the macOS Main Thread outside `MAIN_THREAD_STATE` borrow (`C6`).
        unsafe {
            NSEvent::removeMonitor(&mon);
        }
    }
}

fn apply_secure_input_update_on_main(
    mtm: MainThreadMarker,
    update: SecureInputUpdate,
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
) {
    match update {
        SecureInputUpdate::Unchanged => {}
        SecureInputUpdate::Activated(culprit) => {
            super::repeat::cancel();
            let mon_id = focused_monitor_id.lock().ok().and_then(|g| g.clone());
            HUD_MANAGER.with(|cell| {
                cell.borrow_mut()
                    .show_secure_input(mtm, &culprit, mon_id.as_deref());
            });
            if let Some(tray) = tray_manager() {
                tray.update_secure_input(mtm, Some(culprit.display_name.clone()));
            }
            arm_secure_input_active_timer_on_main(Arc::clone(focused_monitor_id));
        }
        SecureInputUpdate::Deactivated => {
            HUD_MANAGER.with(|cell| {
                cell.borrow().hide_secure_input();
            });
            if let Some(tray) = tray_manager() {
                tray.update_secure_input(mtm, None);
            }
            cancel_secure_input_active_timer_on_main();
        }
    }
}

fn probe_secure_input_on_main(force: bool, focused_monitor_id: &Arc<Mutex<Option<String>>>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let update = SECURE_INPUT_STATE.with(|cell| cell.borrow_mut().probe(force));
    apply_secure_input_update_on_main(mtm, update, focused_monitor_id);
}

fn set_secure_input_screen_locked_on_main(
    locked: bool,
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
) {
    if let Some(tray) = tray_manager() {
        tray.set_screen_locked(locked);
    }
    if locked {
        super::repeat::cancel();
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let update = SECURE_INPUT_STATE.with(|cell| cell.borrow_mut().set_screen_locked(locked));
    apply_secure_input_update_on_main(mtm, update, focused_monitor_id);
}

fn set_secure_input_display_asleep_on_main(
    asleep: bool,
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
) {
    if let Some(tray) = tray_manager() {
        tray.set_display_asleep(asleep);
    }
    if asleep {
        super::repeat::cancel();
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let update = SECURE_INPUT_STATE.with(|cell| cell.borrow_mut().set_display_asleep(asleep));
    apply_secure_input_update_on_main(mtm, update, focused_monitor_id);
}

fn arm_secure_input_active_timer_on_main(focused_monitor_id: Arc<Mutex<Option<String>>>) {
    MAIN_THREAD_STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else {
            return;
        };
        if st.secure_input_timer.is_some() {
            return;
        }
        // SAFETY: `_dispatch_source_type_timer` is a static libdispatch source descriptor on Main Queue.
        let timer = unsafe {
            DispatchSource::new(
                (&raw const _dispatch_source_type_timer).cast_mut(),
                0,
                0,
                Some(DispatchQueue::main()),
            )
        };
        let interval_ns =
            u64::try_from(SECURE_INPUT_ACTIVE_POLL.as_nanos()).unwrap_or(1_500_000_000);
        let start = DispatchTime::NOW.time(i64::try_from(interval_ns).unwrap_or(1_500_000_000));
        timer.set_timer(start, interval_ns, 250_000_000);
        let block = RcBlock::new(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                probe_secure_input_on_main(true, &focused_monitor_id);
            }));
        });
        // SAFETY: `set_event_handler_with_block` copies `block`; panics are caught inside `block`.
        unsafe {
            timer.set_event_handler_with_block(RcBlock::as_ptr(&block));
        }
        timer.resume();
        st.secure_input_timer = Some(timer);
    });
}

fn cancel_secure_input_active_timer_on_main() {
    let timer = MAIN_THREAD_STATE.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .and_then(|st| st.secure_input_timer.take())
    });
    if let Some(t) = timer {
        t.cancel();
    }
}

/// Queries `(major, minor)` macOS version once via `NSProcessInfo` (`TDD.md §7.3.4`).
#[must_use]
pub fn read_macos_version() -> Option<(u32, u32)> {
    let ver = NSProcessInfo::processInfo().operatingSystemVersion();
    let major = u32::try_from(ver.majorVersion).ok()?;
    let minor = u32::try_from(ver.minorVersion).ok()?;
    Some((major, minor))
}

// Identify hardware on the main thread only. A synthetic NSScreen fallback
// number must never select the built-in screen for a cross-display move.
fn resize_park_display(mtm: MainThreadMarker) -> u32 {
    if std::env::var("AEROGRID_EXPERIMENTAL_RESIZE_PARK").as_deref() != Ok("1") {
        return 0;
    }
    let screens = NSScreen::screens(mtm);
    let mut found = 0;
    for idx in 0..screens.count() {
        let desc = screens.objectAtIndex(idx).deviceDescription();
        let Some(number) = desc
            .objectForKey(ns_string!("NSScreenNumber"))
            .and_then(|v| v.downcast::<NSNumber>().ok())
        else {
            return 0;
        };
        let id = number.unsignedIntValue();
        if objc2_core_graphics::CGDisplayIsBuiltin(id) {
            if found != 0 {
                return 0;
            }
            found = id;
        }
    }
    found
}

/// Returns the Dock edge when macOS Dock autohide is enabled so transient Mission Control Dock
/// reveals do not shrink `work_area`. Leaves side edges untouched when Stage Manager is active.
fn autohide_dock_edge() -> Option<DockEdge> {
    use objc2_foundation::NSUserDefaults;

    let defaults = NSUserDefaults::standardUserDefaults();
    let dock = defaults.persistentDomainForName(ns_string!("com.apple.dock"))?;
    let autohide = dock
        .objectForKey(ns_string!("autohide"))
        .and_then(|obj| obj.downcast::<NSNumber>().ok())
        .is_some_and(|n| n.boolValue());
    if !autohide {
        return None;
    }
    let edge = dock
        .objectForKey(ns_string!("orientation"))
        .and_then(|obj| obj.downcast::<NSString>().ok())
        .map_or(DockEdge::Bottom, |s| match s.to_string().as_str() {
            "left" => DockEdge::Left,
            "right" => DockEdge::Right,
            _ => DockEdge::Bottom,
        });
    if matches!(edge, DockEdge::Left | DockEdge::Right) {
        let stage_manager_enabled = defaults
            .persistentDomainForName(ns_string!("com.apple.WindowManager"))
            .and_then(|wm| wm.objectForKey(ns_string!("GloballyEnabled")))
            .and_then(|obj| obj.downcast::<NSNumber>().ok())
            .is_some_and(|n| n.boolValue());
        if stage_manager_enabled {
            return None;
        }
    }
    Some(edge)
}

/// Enumerates all live displays strictly via `NSScreen::screens(mtm)` (NEVER `NSScreen::mainScreen`,
/// `AGENTS.md §4`).
#[must_use]
pub fn enumerate_nsscreens(mtm: MainThreadMarker) -> Vec<RawMacOsDisplay> {
    let screens = NSScreen::screens(mtm);
    let count = screens.count();
    let mut out = Vec::with_capacity(count);
    let key = ns_string!("NSScreenNumber");
    let dock_edge = autohide_dock_edge();
    for idx in 0..count {
        let screen = screens.objectAtIndex(idx);
        let frame = screen.frame();
        let vis = screen.visibleFrame();
        let backing_scale_factor = screen.backingScaleFactor();
        let name = screen.localizedName().to_string();
        let desc = screen.deviceDescription();
        let cg_display_id = desc
            .objectForKey(key)
            .and_then(|obj| obj.downcast::<NSNumber>().ok())
            .map_or_else(
                || u32::try_from(idx.saturating_add(1)).unwrap_or(u32::MAX),
                |num| num.unsignedIntValue(),
            );
        let mut display = RawMacOsDisplay {
            cg_display_id,
            name,
            appkit_frame: AppKitRect {
                x: frame.origin.x,
                y: frame.origin.y,
                width: frame.size.width,
                height: frame.size.height,
            },
            appkit_visible_frame: AppKitRect {
                x: vis.origin.x,
                y: vis.origin.y,
                width: vis.size.width,
                height: vis.size.height,
            },
            backing_scale_factor,
        };
        expand_autohide_dock_inset(&mut display, dock_edge);
        out.push(display);
    }
    out
}

#[must_use]
fn recovery_monitors_from_nsscreens(mtm: MainThreadMarker) -> Vec<MacOsRecoveryMonitor> {
    let raw = enumerate_nsscreens(mtm);
    normalize_macos_monitors(&raw)
        .into_iter()
        .map(|m| MacOsRecoveryMonitor {
            display_id: m.id,
            rect: m.work_area,
            is_visible_work_area: true,
        })
        .collect()
}

fn extract_running_app_meta(app: &NSRunningApplication) -> Option<AppMetadata> {
    let pid = u32::try_from(app.processIdentifier()).ok()?;
    if pid == 0 {
        return None;
    }
    let app_id = app
        .bundleIdentifier()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let app_name = app
        .localizedName()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let activation_policy = match app.activationPolicy() {
        NSApplicationActivationPolicy::Regular => MacosActivationPolicy::Regular,
        NSApplicationActivationPolicy::Accessory => MacosActivationPolicy::Accessory,
        _ => MacosActivationPolicy::Prohibited,
    };
    Some(AppMetadata {
        pid,
        app_id,
        app_name,
        activation_policy,
        is_hidden: app.isHidden(),
    })
}

fn running_app_from_notification(notif: &NSNotification) -> Option<Retained<NSRunningApplication>> {
    let info = notif.userInfo()?;
    // SAFETY: `NSWorkspaceApplicationKey` is a static `NSString` key documented to map to
    // `NSRunningApplication` in `NSWorkspace` application notifications.
    let obj = unsafe { info.objectForKey(NSWorkspaceApplicationKey) }?;
    obj.downcast::<NSRunningApplication>().ok()
}

fn enumerate_all_regular_apps_on_main(self_pid: u32, pool: &PidWorkerPool) {
    let ws = NSWorkspace::sharedWorkspace();
    let apps = ws.runningApplications();
    let count = apps.count();
    for idx in 0..count {
        let app = apps.objectAtIndex(idx);
        if let Some(meta) = extract_running_app_meta(&app) {
            if meta.pid != self_pid
                && meta.app_id != LOCK_SCREEN_BUNDLE_ID
                && meta.activation_policy == MacosActivationPolicy::Regular
            {
                pool.enumerate_app(meta);
            }
        }
    }
    // Also lazily include frontmost app if it is `.accessory`/`.prohibited` (upstream parity, `M9`).
    if let Some(front) = ws.frontmostApplication() {
        if let Some(meta) = extract_running_app_meta(&front) {
            if meta.pid != self_pid
                && meta.app_id != LOCK_SCREEN_BUNDLE_ID
                && meta.activation_policy != MacosActivationPolicy::Regular
            {
                pool.enumerate_app(meta);
            }
        }
    }
}

/// Posts a synthetic `ApplicationDefined` event and calls `NSApplication::stop(None)` so
/// `NSApplication::run()` exits promptly instead of blocking until the next OS event (`H2`).
fn stop_nsapp_on_main_thread(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    // Abort any active `NSAlert::runModal()` session first so `stop:` actually unwinds `app.run()` (`#8`).
    app.abortModal();
    app.stop(None);
    if let Some(ev) = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::ApplicationDefined,
        NSPoint::new(0.0, 0.0),
        NSEventModifierFlags::empty(),
        0.0,
        0,
        None,
        0,
        0,
        0,
    ) {
        app.postEvent_atStart(&ev, true);
    }
}

/// Executes standalone `--recover-only` macOS WAL crash recovery (`TDD.md §10.2`, `H4`, `M4`).
///
/// Monitor resolution precedence (`M4`):
/// 1. Live `NSScreen::screens(mtm)` (after minimal `NSApplication::sharedApplication` check-in without `app.run()`)
/// 2. Live `CGDisplayBounds` fallback (`is_visible_work_area = false`, applying `40 pt` notch inset)
///
/// Persisted bounds alone cannot establish live visibility.
///
/// # Errors
/// Returns `Ok(MacOsRecoveryOutcome::default())` immediately when `entries` is empty (zero hidden
/// windows to restore, no TCC trust required). For any non-empty `entries`, returns `Err` without
/// touching `recovery.json` if macOS Accessibility trust is NOT granted (`H4`).
pub fn recover_macos_windows_from_wal(
    entries: &[RecoveryEntry],
    _wal_monitors: &[MacOsRecoveryMonitor],
    timeout: Duration,
) -> Result<MacOsRecoveryOutcome, String> {
    crate::recovery::recover_macos_windows_from_wal_with(
        entries,
        || is_accessibility_trusted(false),
        |non_empty_entries| {
            // Minimal `NSApplication` check-in (without `app.run()`) when invoked on Main Thread so
            // `NSScreen::screens(mtm)` returns real `visibleFrame` work areas (`M4`).
            let mut monitors = if let Some(mtm) = MainThreadMarker::new() {
                let app = NSApplication::sharedApplication(mtm);
                let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
                recovery_monitors_from_nsscreens(mtm)
            } else {
                Vec::new()
            };
            if monitors.is_empty() {
                monitors = cg_fallback_recovery_monitors();
            }

            recover_macos_entries_parallel(non_empty_entries, &monitors, timeout)
        },
    )
}

type SharedEngineSlot = Arc<Mutex<Option<Arc<MacOsEngine<LiveMacOsDriver>>>>>;

struct BuiltLiveEngine {
    pool: Arc<PidWorkerPool>,
    engine: Arc<MacOsEngine<LiveMacOsDriver>>,
    refresh_slot: SharedEngineSlot,
}

struct LiveRuntimeShared {
    primary_screen_height: Arc<Mutex<f64>>,
    focused_monitor_id: Arc<Mutex<Option<String>>>,
    desired_ffm_monitor: Arc<AtomicBool>,
    ffm_mailbox: Arc<FfmProbeMailbox>,
}

fn build_volume_controller(
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
) -> CoreAudioVolumeController {
    let mon_for_hud = Arc::clone(focused_monitor_id);
    CoreAudioVolumeController::new(Arc::new(move |percent, muted| {
        let mon_ref = Arc::clone(&mon_for_hud);
        DispatchQueue::main().exec_async(move || {
            let Some(mtm_inner) = MainThreadMarker::new() else {
                return;
            };
            let mon_id = mon_ref.lock().ok().and_then(|g| g.clone());
            let hud_gen = HUD_MANAGER.with(|cell| {
                cell.borrow_mut()
                    .show_volume(mtm_inner, percent, muted, mon_id.as_deref())
            });
            MacOsHudManager::schedule_volume_dismiss(hud_gen, |expected_gen| {
                HUD_MANAGER.with(|cell| cell.borrow().dismiss_volume_if_gen(expected_gen));
            });
        });
    }))
}

fn build_tray_updater(
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
) -> Arc<dyn Fn(TrayMenuState) + Send + Sync> {
    let mon_for_tray_update = Arc::clone(focused_monitor_id);
    Arc::new(move |state: TrayMenuState| {
        if let Some(ref mon_id) = state.focused_monitor_id
            && let Ok(mut slot) = mon_for_tray_update.lock()
        {
            *slot = Some(mon_id.clone());
        }
        DispatchQueue::main().exec_async(move || {
            let Some(mtm_inner) = MainThreadMarker::new() else {
                return;
            };
            if let Some(tray) = tray_manager() {
                tray.update_state(mtm_inner, state);
            }
        });
    })
}

fn build_hotkey_replacer() -> Arc<dyn Fn(Vec<CarbonHotkeySpec>, HotkeyReplaceDoneCb) + Send + Sync>
{
    Arc::new(
        move |specs: Vec<CarbonHotkeySpec>, on_done: HotkeyReplaceDoneCb| {
            DispatchQueue::main().exec_async(move || {
                let failed = MAIN_THREAD_STATE.with(|cell| {
                    cell.borrow_mut()
                        .as_mut()
                        .and_then(|st| st.carbon.as_mut())
                        .map_or_else(
                            // Never silently report 0 warnings if Carbon handler failed to install (`M3`).
                            || {
                                specs
                                    .iter()
                                    .cloned()
                                    .map(|s| (s, OSSTATUS_EVENT_INTERNAL_ERR))
                                    .collect()
                            },
                            |mgr| mgr.replace_hotkeys(&specs),
                        )
                });
                on_done(failed);
            });
        },
    )
}

fn build_live_engine(
    mtm: MainThreadMarker,
    start: MacOsRuntimeStart,
    macos_version: Option<(u32, u32)>,
    initial_monitors: Vec<MonitorInfo>,
    frontmost_pid: Arc<AtomicU32>,
    shared: &LiveRuntimeShared,
) -> BuiltLiveEngine {
    let pool = Arc::new(PidWorkerPool::new(
        start.experimental_native_tabs,
        frontmost_pid,
    ));

    let replace_hotkeys_async = build_hotkey_replacer();

    let pool_for_refresh = Arc::clone(&pool);
    let engine_slot_for_refresh: SharedEngineSlot = Arc::new(Mutex::new(None));
    let engine_slot_clone = Arc::clone(&engine_slot_for_refresh);
    let self_pid = start.self_pid;
    let height_for_refresh = Arc::clone(&shared.primary_screen_height);
    let full_refresh_async = Arc::new(move |_epoch: u64| {
        let pool_ref = Arc::clone(&pool_for_refresh);
        let eng_slot = Arc::clone(&engine_slot_clone);
        let height_ref = Arc::clone(&height_for_refresh);
        DispatchQueue::main().exec_async(move || {
            if let Some(mtm_inner) = MainThreadMarker::new() {
                let raw = enumerate_nsscreens(mtm_inner);
                if let Ok(mut h) = height_ref.lock() {
                    *h = primary_screen_height_from_raw(&raw);
                }
                if let Some(eng) = eng_slot.lock().ok().and_then(|g| g.clone()) {
                    eng.set_resize_park_display(resize_park_display(mtm_inner));
                    let _ = eng.on_display_reconfigured(&raw);
                }
                enumerate_all_regular_apps_on_main(self_pid, &pool_ref);
            }
        });
    });

    let volume = build_volume_controller(&shared.focused_monitor_id);
    let login_item = LoginItemManager::new();

    let ffm_flag = Arc::clone(&shared.desired_ffm_monitor);
    let eng_slot_for_ffm = Arc::clone(&engine_slot_for_refresh);
    let height_for_ffm = Arc::clone(&shared.primary_screen_height);
    let mb_for_ffm = Arc::clone(&shared.ffm_mailbox);
    let toggle_ffm_monitor = Arc::new(move |enabled: bool| {
        ffm_flag.store(enabled, Ordering::Release);
        let flag = Arc::clone(&ffm_flag);
        let eng_slot = Arc::clone(&eng_slot_for_ffm);
        let height = Arc::clone(&height_for_ffm);
        let mb = Arc::clone(&mb_for_ffm);
        DispatchQueue::main().exec_async(move || {
            if let Some(eng) = eng_slot.lock().ok().and_then(|g| g.clone()) {
                reconcile_ffm_monitor_on_main(&flag, &eng, &height, &mb);
            }
        });
    });

    let update_tray = build_tray_updater(&shared.focused_monitor_id);

    let mon_for_secure = Arc::clone(&shared.focused_monitor_id);
    let probe_secure_input = Arc::new(move || {
        let mon_ref = Arc::clone(&mon_for_secure);
        DispatchQueue::main().exec_async(move || {
            probe_secure_input_on_main(false, &mon_ref);
        });
    });

    let driver = Arc::new(LiveMacOsDriver::new(
        Arc::clone(&pool),
        macos_version,
        replace_hotkeys_async,
        full_refresh_async,
        volume,
        login_item,
        toggle_ffm_monitor,
        update_tray,
        probe_secure_input,
    ));
    // A zero-height content rect isolates the frame decoration in AppKit points.
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Resizable
        | NSWindowStyleMask::Miniaturizable;
    let decoration = NSWindow::frameRectForContentRect_styleMask(NSRect::ZERO, style, mtm);
    let engine = Arc::new(
        MacOsEngine::new(
            driver,
            start.clock,
            start.event_sink,
            MacOsEngineConfig {
                self_pid: start.self_pid,
                experimental_native_tabs: start.experimental_native_tabs,
                hidden_app_policy: start.hidden_app_policy,
                initial_monitors,
            },
        )
        .with_standard_title_bar(decoration.size.height),
    );
    engine.set_resize_park_display(resize_park_display(mtm));
    let engine_dyn: Arc<dyn PidWorkerEngineCallbacks> = engine.clone();
    pool.attach_engine(Arc::downgrade(&engine_dyn));
    if let Ok(mut g) = engine_slot_for_refresh.lock() {
        *g = Some(Arc::clone(&engine));
    }
    BuiltLiveEngine {
        pool,
        engine,
        refresh_slot: engine_slot_for_refresh,
    }
}

/// Runs the live macOS `NSApplication` Main-Thread event loop (`TDD.md §7.2`, `C1`–`C4`, `H1`–`H6`).
///
/// Must be called strictly on the process's OS Main Thread (enforced at runtime via `MainThreadMarker`).
///
/// # Errors
/// Returns `Err` if called off the OS Main Thread or if `on_ready` fails during startup.
#[allow(clippy::too_many_lines)]
pub fn run_macos_main_loop<F>(start: MacOsRuntimeStart, on_ready: F) -> Result<(), String>
where
    F: FnOnce(MacOsLiveHandle) -> Result<MacOsShutdownHooks, String>,
{
    let mtm = MainThreadMarker::new().ok_or_else(|| {
        "macOS NSApplication runtime must start on the process OS Main Thread".to_owned()
    })?;

    // 1. Initialize NSApplication as menu-bar / accessory daemon (no Dock icon) & set global AX timeout.
    let app = NSApplication::sharedApplication(mtm);
    let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    configure_system_wide_ax_timeout();

    let self_pid = start.self_pid;
    let macos_version = read_macos_version();
    let initial_raw_screens = enumerate_nsscreens(mtm);
    let primary_screen_height = Arc::new(Mutex::new(primary_screen_height_from_raw(
        &initial_raw_screens,
    )));
    let initial_monitors = normalize_macos_monitors(&initial_raw_screens);
    let focused_monitor_id = Arc::new(Mutex::new(
        initial_monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| initial_monitors.first())
            .map(|m| m.id.clone()),
    ));
    let initial_frontmost = NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .and_then(|a| u32::try_from(a.processIdentifier()).ok())
        .unwrap_or(0);
    let frontmost_pid = Arc::new(AtomicU32::new(initial_frontmost));
    let desired_ffm_monitor = Arc::new(AtomicBool::new(false));
    let ffm_mailbox = Arc::new(FfmProbeMailbox::default());
    let pending_tcc_reset_bundle: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let shared = LiveRuntimeShared {
        primary_screen_height: Arc::clone(&primary_screen_height),
        focused_monitor_id: Arc::clone(&focused_monitor_id),
        desired_ffm_monitor: Arc::clone(&desired_ffm_monitor),
        ffm_mailbox: Arc::clone(&ffm_mailbox),
    };

    // 2. Construct Per-PID worker pool + async Main-Queue driver + pure `MacOsEngine`.
    let BuiltLiveEngine {
        pool,
        engine,
        refresh_slot: engine_slot_for_refresh,
    } = build_live_engine(
        mtm,
        start,
        macos_version,
        initial_monitors.clone(),
        Arc::clone(&frontmost_pid),
        &shared,
    );

    // 3. Install Main-Thread Carbon hotkey handler (`H3`, `M3`).
    let engine_for_hotkey = Arc::clone(&engine);
    let carbon = match CarbonHotkeyManager::install(Arc::new(move |spec, permit| {
        if let Some(permit) = permit {
            engine_for_hotkey.on_carbon_repeat(spec, permit);
        } else {
            let _ = engine_for_hotkey.on_carbon_hotkey_fired(spec);
        }
    })) {
        Ok(mgr) => Some(mgr),
        Err(status) => {
            eprintln!(
                "ERROR: Carbon InstallEventHandler failed (OSStatus {status}); global hotkeys unavailable"
            );
            None
        }
    };

    MAIN_THREAD_STATE.with(|cell| {
        *cell.borrow_mut() = Some(MainThreadState {
            carbon,
            workspace_tokens: Vec::new(),
            distributed_tokens: Vec::new(),
            default_tokens: Vec::new(),
            mouse_down_monitor: None,
            mouse_up_monitor: None,
            mouse_moved_monitor: None,
            sigterm_source: None,
            sigint_source: None,
            secure_input_timer: None,
        });
    });

    // 4. Register shutdown orchestration closure (`C4` 6-step shutdown + safe post-restore TCC reset, `C2`).
    let hooks_slot: Arc<Mutex<Option<ActiveShutdownHooks>>> = Arc::new(Mutex::new(None));
    let trigger_shutdown = build_shutdown_trigger(
        Arc::clone(&hooks_slot),
        Arc::clone(&pool),
        Arc::clone(&engine),
        Arc::clone(&pending_tcc_reset_bundle),
    );

    // 4b. Install 2× Retina `NSStatusBar` tray in sibling `TRAY_MANAGER` (`C3`).
    let eng_for_tray = Arc::clone(&engine);
    let quit_from_tray = Arc::clone(&trigger_shutdown);
    let tcc_bundle_slot = Arc::clone(&pending_tcc_reset_bundle);
    let tcc_shutdown = Arc::clone(&trigger_shutdown);
    let tray = MacOsTrayManager::install(
        mtm,
        Arc::clone(&ffm_mailbox.gate),
        Arc::new(move |action| {
            if action == TrayAction::Quit {
                quit_from_tray();
            } else {
                eng_for_tray.on_tray_action(action);
            }
        }),
        Arc::new(move |bundle_id| {
            if let Ok(mut slot) = tcc_bundle_slot.lock() {
                *slot = Some(bundle_id);
            }
            tcc_shutdown();
        }),
    );
    TRAY_MANAGER.with(|cell| {
        *cell.borrow_mut() = Some(Rc::new(tray));
    });

    // 5. Hand live handle to `aero-daemon` BEFORE `ignore_termination_signals_for_gcd()` so the
    //    sibling `aerogrid-watchdog` spawns via Apple's `posix_spawn` fast path with `SIG_DFL` (`M6`).
    let live_handle = MacOsLiveHandle {
        engine: Arc::clone(&engine),
        initial_monitors,
        request_shutdown: Arc::clone(&trigger_shutdown),
    };
    let hooks = match on_ready(live_handle) {
        Ok(h) => h,
        Err(err) => {
            teardown_all_main_thread_resources();
            engine.mark_all_stopped();
            pool.shutdown_all(Duration::from_millis(500));
            return Err(err);
        }
    };

    // 6. Populate `hooks_slot` BEFORE arming GCD signal sources or starting IPC serving (`H1`).
    let MacOsShutdownHooks {
        start_serving,
        quiesce_daemon,
        finalize_after_restore,
    } = hooks;
    if let Ok(mut slot) = hooks_slot.lock() {
        *slot = Some(ActiveShutdownHooks {
            quiesce_daemon,
            finalize_after_restore,
        });
    }

    // 7. Install GCD `SIGTERM`/`SIGINT` signal sources & Main-Thread NS observers (`C4`, `M6`, `C6`).
    install_signals_and_observers(
        self_pid,
        &engine,
        &pool,
        frontmost_pid,
        &primary_screen_height,
        &focused_monitor_id,
        &trigger_shutdown,
    );
    // Reconcile FFM monitor once after `MAIN_THREAD_STATE` init in case startup config enabled FFM (`C6`).
    reconcile_ffm_monitor_on_main(
        &desired_ffm_monitor,
        &engine,
        &primary_screen_height,
        &ffm_mailbox,
    );

    // 8. Queue initial regular apps onto Per-PID workers BEFORE starting IPC / `after-startup-command` (`H1`).
    enumerate_all_regular_apps_on_main(self_pid, &pool);

    // 9. Start IPC server, shutdown bridge & `after-startup-command` now that `hooks_slot` is populated (`H1`).
    start_serving();
    app.run();

    teardown_all_main_thread_resources();
    if let Ok(mut g) = engine_slot_for_refresh.lock() {
        *g = None;
    }
    Ok(())
}

fn install_signals_and_observers(
    self_pid: u32,
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    pool: &Arc<PidWorkerPool>,
    frontmost_pid: Arc<AtomicU32>,
    primary_screen_height: &Arc<Mutex<f64>>,
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
    trigger_shutdown: &Arc<dyn Fn() + Send + Sync>,
) {
    ignore_termination_signals_for_gcd();
    let sigterm_source = install_gcd_signal_source(libc::SIGTERM, Arc::clone(trigger_shutdown));
    let sigint_source = install_gcd_signal_source(libc::SIGINT, Arc::clone(trigger_shutdown));
    let observers = register_main_thread_observers(
        self_pid,
        engine,
        pool,
        frontmost_pid,
        primary_screen_height,
        focused_monitor_id,
    );
    MAIN_THREAD_STATE.with(|cell| {
        if let Some(ref mut st) = *cell.borrow_mut() {
            st.workspace_tokens = observers.workspace_tokens;
            st.distributed_tokens = observers.distributed_tokens;
            st.default_tokens = observers.default_tokens;
            st.mouse_down_monitor = observers.mouse_down_monitor;
            st.mouse_up_monitor = observers.mouse_up_monitor;
            st.sigterm_source = Some(sigterm_source);
            st.sigint_source = Some(sigint_source);
        }
    });
}

fn build_shutdown_trigger(
    hooks_slot: Arc<Mutex<Option<ActiveShutdownHooks>>>,
    pool: Arc<PidWorkerPool>,
    engine: Arc<MacOsEngine<LiveMacOsDriver>>,
    pending_tcc_reset_bundle: Arc<Mutex<Option<String>>>,
) -> Arc<dyn Fn() + Send + Sync> {
    let shutdown_started = Arc::new(AtomicBool::new(false));
    Arc::new(move || {
        if shutdown_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let hooks = hooks_slot.lock().ok().and_then(|mut slot| slot.take());
        let pool_ref = Arc::clone(&pool);
        let eng_ref = Arc::clone(&engine);
        let tcc_slot = Arc::clone(&pending_tcc_reset_bundle);
        let _ = std::thread::Builder::new()
            .name("macos-shutdown".to_owned())
            .spawn(move || {
                // C4 Steps 1–3: quiesce IPC + stop Brain without restore + await PlanCoordinator idle.
                let (snapshot, finalize_cb) = match hooks {
                    Some(h) => (Some((h.quiesce_daemon)()), Some(h.finalize_after_restore)),
                    None => (None, None),
                };

                // C4 Step 4a: tear down Main-Thread observers, tray, HUDs & Carbon hotkeys, and
                // snapshot fresh `NSScreen` work areas strictly on Main Queue.
                let (mon_tx, mon_rx) = mpsc::sync_channel::<Vec<MacOsRecoveryMonitor>>(1);
                DispatchQueue::main().exec_async(move || {
                    teardown_all_main_thread_resources();
                    let mons = MainThreadMarker::new()
                        .map(recovery_monitors_from_nsscreens)
                        .unwrap_or_default();
                    let _ = mon_tx.send(mons);
                });
                let mut monitors = mon_rx
                    .recv_timeout(Duration::from_millis(500))
                    .unwrap_or_default();
                if monitors.is_empty() {
                    monitors = cg_fallback_recovery_monitors();
                }

                // C4 Step 4b: mark all workers stopped BEFORE joining so no in-flight worker can
                // execute `exec_pid_hide` concurrently with Step 5 restore (`H1`).
                eng_ref.mark_all_stopped();
                if !pool_ref.shutdown_all(Duration::from_millis(1200)) {
                    // Never hand the lock or watchdog pipe to a restorer while a late AX
                    // write can still land. Kernel teardown releases both after termination.
                    std::process::abort();
                }

                // C4 Step 5: run ONE bounded parallel idempotent restore pass (`1500 ms`).
                let quiesced_entries=snapshot.map_or_else(Vec::new,|snapshot|snapshot());
                let outcome = recover_macos_entries_parallel(
                    &quiesced_entries,
                    &monitors,
                    Duration::from_millis(1500),
                );
                let all_restored = outcome.all_restored();

                // C4 Step 6: conditionally delete WAL & write `b'C'` watchdog sentinel, drop
                // socket lock, and join Tokio runtime.
                if let Some(finalize) = finalize_cb {
                    finalize(outcome);
                }

                // C2: ONLY reset TCC Accessibility if user explicitly requested it AND 100% of
                // parked windows were confirmed restored (`all_restored == true`)!
                if let Some(bundle_id) = tcc_slot.lock().ok().and_then(|mut g| g.take()) {
                    if all_restored {
                        run_post_restore_tcc_reset(&bundle_id);
                    } else {
                        eprintln!(
                            "ERROR: aborting Accessibility permission reset for '{bundle_id}' because some windows were not restored; recovery.json preserved"
                        );
                    }
                }

                // C4 Step 7: stop `NSApplication::run()` cleanly with synthetic wake event (`H2`).
                DispatchQueue::main().exec_async(|| {
                    if let Some(mtm_stop) = MainThreadMarker::new() {
                        stop_nsapp_on_main_thread(mtm_stop);
                    }
                });
            });
    })
}

fn install_gcd_signal_source(
    sig: libc::c_int,
    on_signal: Arc<dyn Fn() + Send + Sync>,
) -> DispatchRetained<DispatchSource> {
    let sig_usize = usize::try_from(sig).unwrap_or(0);
    // SAFETY: `_dispatch_source_type_signal` is a static libdispatch source descriptor; `sig` is a
    // valid POSIX signal number ignored via `ignore_termination_signals_for_gcd()`.
    let source = unsafe {
        DispatchSource::new(
            (&raw const _dispatch_source_type_signal).cast_mut(),
            sig_usize,
            0,
            Some(DispatchQueue::main()),
        )
    };
    let block = RcBlock::new(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            on_signal();
        }));
    });
    // SAFETY: `dispatch_source_set_event_handler` copies `block` internally; `block` catches panics.
    unsafe {
        source.set_event_handler_with_block(RcBlock::as_ptr(&block));
    }
    source.resume();
    source
}

struct RegisteredObservers {
    workspace_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    distributed_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    default_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    mouse_down_monitor: Option<Retained<AnyObject>>,
    mouse_up_monitor: Option<Retained<AnyObject>>,
}

fn register_main_thread_observers(
    self_pid: u32,
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    pool: &Arc<PidWorkerPool>,
    frontmost_pid: Arc<AtomicU32>,
    primary_screen_height: &Arc<Mutex<f64>>,
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
) -> RegisteredObservers {
    let mut workspace_tokens = register_workspace_app_observers(
        self_pid,
        engine,
        pool,
        frontmost_pid,
        Arc::clone(focused_monitor_id),
    );
    let session = Arc::new(SessionConditions::default());
    workspace_tokens.extend(register_workspace_session_observers(
        engine,
        focused_monitor_id,
        &session,
    ));
    let distributed_tokens =
        register_distributed_screen_lock_observers(engine, focused_monitor_id, &session);
    let default_tokens = register_display_param_observer(engine, Arc::clone(primary_screen_height));

    let mouse_down_monitor = {
        let eng_ref = Arc::clone(engine);
        let height_ref = Arc::clone(primary_screen_height);
        let block = RcBlock::new(move |ev: NonNull<NSEvent>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let pt = current_mouse_point_top_left(&height_ref);
                // SAFETY: AppKit supplies a non-null event valid for this main-thread
                // callback. Read its flags synchronously without retaining it or
                // reentering the run loop; the callback catches Rust panics.
                let flags = unsafe { ev.as_ref() }.modifierFlags();
                eng_ref.on_left_mouse_down(pt, flags.contains(NSEventModifierFlags::Option));
            }));
        });
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(NSEventMask::LeftMouseDown, &block)
    };
    let mouse_up_monitor = {
        let eng_ref = Arc::clone(engine);
        let height_ref = Arc::clone(primary_screen_height);
        let mon_ref = Arc::clone(focused_monitor_id);
        let block = RcBlock::new(move |_ev: NonNull<NSEvent>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let pt = current_mouse_point_top_left(&height_ref);
                let _ = eng_ref.on_left_mouse_up_at(Some(pt));
                probe_secure_input_on_main(false, &mon_ref);
            }));
        });
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(NSEventMask::LeftMouseUp, &block)
    };
    RegisteredObservers {
        workspace_tokens,
        distributed_tokens,
        default_tokens,
        mouse_down_monitor,
        mouse_up_monitor,
    }
}

fn add_workspace_app_observer(
    ws_nc: &NSNotificationCenter,
    name: &'static objc2_foundation::NSNotificationName,
    handler: impl Fn(Retained<NSRunningApplication>) + Send + Sync + 'static,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let block = RcBlock::new(move |notif: NonNull<NSNotification>| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `notif` is a valid borrowed `NSNotification` for the block call.
            let notif_ref = unsafe { notif.as_ref() };
            if let Some(app) = running_app_from_notification(notif_ref) {
                handler(app);
            }
        }));
    });
    // SAFETY: Static AppKit notification name; returned token is stored for removal (`H2`, `L4`).
    unsafe { ws_nc.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) }
}

fn register_workspace_app_observers(
    self_pid: u32,
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    pool: &Arc<PidWorkerPool>,
    frontmost_pid: Arc<AtomicU32>,
    focused_monitor_id: Arc<Mutex<Option<String>>>,
) -> Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
    let ws_nc = NSWorkspace::sharedWorkspace().notificationCenter();
    // SAFETY: Static AppKit workspace notification constants.
    let (launch_n, term_n, act_n, hide_n, unhide_n) = unsafe {
        (
            NSWorkspaceDidLaunchApplicationNotification,
            NSWorkspaceDidTerminateApplicationNotification,
            NSWorkspaceDidActivateApplicationNotification,
            NSWorkspaceDidHideApplicationNotification,
            NSWorkspaceDidUnhideApplicationNotification,
        )
    };
    let mut ws_tokens = Vec::with_capacity(5);

    let p1 = Arc::clone(pool);
    ws_tokens.push(add_workspace_app_observer(&ws_nc, launch_n, move |app| {
        if let Some(meta) = extract_running_app_meta(&app) {
            if meta.pid != self_pid
                && meta.app_id != LOCK_SCREEN_BUNDLE_ID
                && meta.activation_policy == MacosActivationPolicy::Regular
            {
                p1.on_app_launched(meta);
            }
        }
    }));

    let p2 = Arc::clone(pool);
    let eng2 = Arc::clone(engine);
    ws_tokens.push(add_workspace_app_observer(&ws_nc, term_n, move |app| {
        if let Ok(pid) = u32::try_from(app.processIdentifier()) {
            if pid != 0 && pid != self_pid {
                p2.stop_pid(pid);
                eng2.on_app_terminated(pid);
            }
        }
    }));

    let p3 = Arc::clone(pool);
    ws_tokens.push(add_workspace_app_observer(&ws_nc, act_n, move |app| {
        if let Some(meta) = extract_running_app_meta(&app) {
            frontmost_pid.store(meta.pid, Ordering::Release);
            probe_secure_input_on_main(false, &focused_monitor_id);
            if meta.pid != self_pid && meta.app_id != LOCK_SCREEN_BUNDLE_ID {
                p3.on_app_activated(meta);
            }
        }
    }));

    let p4 = Arc::clone(pool);
    ws_tokens.push(add_workspace_app_observer(&ws_nc, hide_n, move |app| {
        if let Ok(pid) = u32::try_from(app.processIdentifier()) {
            if pid != 0 && pid != self_pid {
                p4.update_app_hidden(pid, true);
            }
        }
    }));

    let p5 = Arc::clone(pool);
    ws_tokens.push(add_workspace_app_observer(&ws_nc, unhide_n, move |app| {
        if let Some(meta) = extract_running_app_meta(&app) {
            if meta.pid != self_pid && meta.app_id != LOCK_SCREEN_BUNDLE_ID {
                p5.update_app_hidden(meta.pid, false);
                p5.enumerate_app(meta);
            }
        }
    }));
    ws_tokens
}

// The three notification pairs are independent. In particular a display can wake
// onto the lock screen, and activating a user session is not a screen unlock.
#[derive(Clone, Copy)]
enum SessionCondition {
    DisplayAsleep = 1,
    Inactive = 2,
    ScreenLocked = 4,
}

#[derive(Debug, PartialEq, Eq)]
enum SessionTransition {
    Lock,
    Unlock,
    Unchanged,
}

#[derive(Default)]
struct SessionConditions(AtomicU8);

impl SessionConditions {
    fn update(&self, condition: SessionCondition, active: bool) -> SessionTransition {
        let bit = condition as u8;
        if active {
            self.0.fetch_or(bit, Ordering::AcqRel);
            SessionTransition::Lock
        } else if self.0.fetch_and(!bit, Ordering::AcqRel) == bit {
            SessionTransition::Unlock
        } else {
            SessionTransition::Unchanged
        }
    }

    fn screen_locked(&self) -> bool {
        self.0.load(Ordering::Acquire) & !(SessionCondition::DisplayAsleep as u8) != 0
    }

    fn notify(
        &self,
        condition: SessionCondition,
        active: bool,
        engine: &MacOsEngine<LiveMacOsDriver>,
        focused_monitor_id: &Arc<Mutex<Option<String>>>,
    ) {
        // Fence the writer before dismissal or any other reentrant AppKit call.
        match self.update(condition, active) {
            SessionTransition::Lock => engine.on_session_locked(),
            SessionTransition::Unlock => engine.on_session_unlocked(),
            SessionTransition::Unchanged => {}
        }
        match condition {
            SessionCondition::DisplayAsleep => {
                set_secure_input_display_asleep_on_main(active, focused_monitor_id);
            }
            SessionCondition::Inactive | SessionCondition::ScreenLocked => {
                set_secure_input_screen_locked_on_main(self.screen_locked(), focused_monitor_id);
            }
        }
    }
}

fn register_workspace_session_observers(
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
    session: &Arc<SessionConditions>,
) -> Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
    let mut tokens = Vec::new();
    let ws_nc = NSWorkspace::sharedWorkspace().notificationCenter();
    // SAFETY: Static AppKit workspace notification constants.
    let (sleep_n, resign_n, wake_n, become_n) = unsafe {
        (
            NSWorkspaceScreensDidSleepNotification,
            NSWorkspaceSessionDidResignActiveNotification,
            NSWorkspaceScreensDidWakeNotification,
            NSWorkspaceSessionDidBecomeActiveNotification,
        )
    };
    for (name, condition, active) in [
        (sleep_n, SessionCondition::DisplayAsleep, true),
        (wake_n, SessionCondition::DisplayAsleep, false),
        (resign_n, SessionCondition::Inactive, true),
        (become_n, SessionCondition::Inactive, false),
    ] {
        let eng_ref = Arc::clone(engine);
        let mon_ref = Arc::clone(focused_monitor_id);
        let session = Arc::clone(session);
        let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                session.notify(condition, active, &eng_ref, &mon_ref);
            }));
        });
        // SAFETY: Static AppKit notification name; token stored for removal (`H2`).
        let tok = unsafe {
            ws_nc.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
        };
        tokens.push(tok);
    }
    tokens
}

fn register_distributed_screen_lock_observers(
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    focused_monitor_id: &Arc<Mutex<Option<String>>>,
    session: &Arc<SessionConditions>,
) -> Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
    let dist_nc = NSDistributedNotificationCenter::defaultCenter();
    let mut tokens = Vec::with_capacity(2);
    for (name, locked) in [
        ("com.apple.screenIsLocked", true),
        ("com.apple.screenIsUnlocked", false),
    ] {
        let eng_ref = Arc::clone(engine);
        let mon_ref = Arc::clone(focused_monitor_id);
        let session = Arc::clone(session);
        let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                session.notify(SessionCondition::ScreenLocked, locked, &eng_ref, &mon_ref);
            }));
        });
        let name = NSString::from_str(name);
        // SAFETY: Distributed notification registration; token stored for removal (`H2`).
        let tok = unsafe {
            dist_nc.addObserverForName_object_queue_usingBlock(Some(&name), None, None, &block)
        };
        tokens.push(tok);
    }
    tokens
}

fn register_display_param_observer(
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    primary_screen_height: Arc<Mutex<f64>>,
) -> Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
    let def_nc = NSNotificationCenter::defaultCenter();
    let eng_ref = Arc::clone(engine);
    let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(mtm_inner) = MainThreadMarker::new() {
                let raw = enumerate_nsscreens(mtm_inner);
                if let Ok(mut h) = primary_screen_height.lock() {
                    *h = primary_screen_height_from_raw(&raw);
                }
                eng_ref.set_resize_park_display(resize_park_display(mtm_inner));
                let _ = eng_ref.on_display_reconfigured(&raw);
            }
        }));
    });
    // SAFETY: Static AppKit screen-parameter notification; token stored for removal (`H2`).
    let tok = unsafe {
        def_nc.addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidChangeScreenParametersNotification),
            None,
            None,
            &block,
        )
    };
    vec![tok]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_recover_macos_windows_from_wal_accepts_empty_entries_without_tcc() {
        let res = recover_macos_windows_from_wal(&[], &[], Duration::from_millis(10));
        assert_eq!(res, Ok(MacOsRecoveryOutcome::default()));
    }

    #[test]
    fn display_wake_and_session_activation_cannot_unlock_a_locked_screen() {
        use SessionCondition::{DisplayAsleep, Inactive, ScreenLocked};
        use SessionTransition::{Lock, Unchanged, Unlock};
        let session = SessionConditions::default();
        assert_eq!(session.update(DisplayAsleep, false), Unchanged);
        assert_eq!(session.update(ScreenLocked, true), Lock);
        assert_eq!(session.update(DisplayAsleep, true), Lock);
        assert_eq!(session.update(DisplayAsleep, false), Unchanged);
        assert_eq!(session.update(Inactive, false), Unchanged);
        assert!(session.screen_locked());
        assert_eq!(session.update(ScreenLocked, false), Unlock);

        assert_eq!(session.update(DisplayAsleep, true), Lock);
        assert_eq!(session.update(Inactive, true), Lock);
        assert_eq!(session.update(ScreenLocked, true), Lock);
        assert_eq!(session.update(ScreenLocked, false), Unchanged);
        assert!(session.screen_locked());
        assert_eq!(session.update(Inactive, false), Unchanged);
        assert!(!session.screen_locked());
        assert_eq!(session.update(DisplayAsleep, false), Unlock);
    }

    #[test]
    fn queued_focus_probe_cannot_cross_an_open_and_close_cycle() {
        let gate = ProbeGate::default();
        let Some(queued) = gate.ticket() else {
            panic!("initially suppressed")
        };
        gate.set_open(true);
        assert_eq!(gate.ticket(), None);
        assert!(!gate.accepts(queued));
        gate.set_open(false);
        assert!(!gate.accepts(queued));
        assert!(gate.ticket().is_some_and(|ticket| gate.accepts(ticket)));
    }
}
