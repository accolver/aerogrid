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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use aero_classify::macos::{LOCK_SCREEN_BUNDLE_ID, MacosActivationPolicy, MacosHiddenAppPolicy};
use aero_platform::{Clock, MonitorInfo, RecoveryEntry};
use block2::RcBlock;
use dispatch2::{
    _dispatch_source_type_signal, DispatchObject, DispatchQueue, DispatchRetained, DispatchSource,
};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy,
    NSApplicationDidChangeScreenParametersNotification, NSEvent, NSEventMask, NSEventModifierFlags,
    NSEventType, NSRunningApplication, NSScreen, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidHideApplicationNotification,
    NSWorkspaceDidLaunchApplicationNotification, NSWorkspaceDidTerminateApplicationNotification,
    NSWorkspaceDidUnhideApplicationNotification, NSWorkspaceScreensDidSleepNotification,
    NSWorkspaceScreensDidWakeNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    NSWorkspaceSessionDidResignActiveNotification,
};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSNumber,
    NSObjectProtocol, NSPoint, NSProcessInfo, NSString, ns_string,
};

use crate::corner::{AppKitRect, RawMacOsDisplay, normalize_macos_monitors};
use crate::engine::{HotkeyReplaceDoneCb, MacOsEngine, MacOsEngineConfig, MacOsEventSink};
use crate::keymap::{CarbonHotkeySpec, OSSTATUS_EVENT_INTERNAL_ERR};
use crate::native::ax::{
    cg_fallback_recovery_monitors, configure_system_wide_ax_timeout, is_accessibility_trusted,
    recover_macos_entries_parallel,
};
use crate::native::carbon::CarbonHotkeyManager;
use crate::native::driver::LiveMacOsDriver;
use crate::native::ffi::ignore_termination_signals_for_gcd;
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

/// Lifecycle & clean-shutdown hooks returned by `aero-daemon`'s `on_ready` callback to execute
/// race-free startup and `C4` Steps 1–6 (`H1`).
pub struct MacOsShutdownHooks {
    /// Invoked strictly AFTER `hooks_slot` is populated and GCD signal sources are installed so
    /// IPC / programmatic shutdown can NEVER observe an empty `hooks_slot` (`H1`).
    pub start_serving: Box<dyn FnOnce() + Send>,
    /// Steps 1–3 (`C4`): stops IPC server, stops Brain via `stop_actor_without_restore()`,
    /// awaits `PlanCoordinator::wait_in_flight_idle()`, and returns final WAL/hidden entries.
    pub quiesce_daemon: Box<dyn FnOnce() -> Vec<RecoveryEntry> + Send>,
    /// Step 6 (`C4`): receives the SINGLE bounded restore pass's [`MacOsRecoveryOutcome`], removes
    /// WAL and emits `b'C'` watchdog sentinel ONLY iff `outcome.all_restored()`, drops socket lock,
    /// and shuts down the Tokio runtime thread cleanly.
    pub finalize_after_restore: Box<dyn FnOnce(MacOsRecoveryOutcome) + Send>,
}

struct ActiveShutdownHooks {
    quiesce_daemon: Box<dyn FnOnce() -> Vec<RecoveryEntry> + Send>,
    finalize_after_restore: Box<dyn FnOnce(MacOsRecoveryOutcome) + Send>,
}

impl std::fmt::Debug for MacOsShutdownHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacOsShutdownHooks").finish_non_exhaustive()
    }
}

/// Main-Thread-confined state (Carbon hotkeys + observer tokens) cleaned up during shutdown (`H2`, `H3`).
struct MainThreadState {
    carbon: Option<CarbonHotkeyManager>,
    workspace_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    distributed_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    default_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    mouse_up_monitor: Option<Retained<AnyObject>>,
    sigterm_source: Option<DispatchRetained<DispatchSource>>,
    sigint_source: Option<DispatchRetained<DispatchSource>>,
}

impl MainThreadState {
    fn teardown_all(&mut self) {
        if let Some(src) = self.sigterm_source.take() {
            src.cancel();
        }
        if let Some(src) = self.sigint_source.take() {
            src.cancel();
        }
        if let Some(mut carbon) = self.carbon.take() {
            carbon.shutdown();
        }
        if let Some(mon) = self.mouse_up_monitor.take() {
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
}

/// Queries `(major, minor)` macOS version once via `NSProcessInfo` (`TDD.md §7.3.4`).
#[must_use]
pub fn read_macos_version() -> Option<(u32, u32)> {
    let ver = NSProcessInfo::processInfo().operatingSystemVersion();
    let major = u32::try_from(ver.majorVersion).ok()?;
    let minor = u32::try_from(ver.minorVersion).ok()?;
    Some((major, minor))
}

/// Enumerates all live displays strictly via `NSScreen::screens(mtm)` (NEVER `NSScreen::mainScreen`,
/// `AGENTS.md §4`).
#[must_use]
pub fn enumerate_nsscreens(mtm: MainThreadMarker) -> Vec<RawMacOsDisplay> {
    let screens = NSScreen::screens(mtm);
    let count = screens.count();
    let mut out = Vec::with_capacity(count);
    let key = ns_string!("NSScreenNumber");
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
        out.push(RawMacOsDisplay {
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
        });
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
/// 3. Persisted `wal_monitors` from `recovery.json`
///
/// # Errors
/// Returns `Err` without touching `recovery.json` if macOS Accessibility trust is NOT granted (`H4`).
pub fn recover_macos_windows_from_wal(
    entries: &[RecoveryEntry],
    wal_monitors: &[MacOsRecoveryMonitor],
    timeout: Duration,
) -> Result<MacOsRecoveryOutcome, String> {
    if !is_accessibility_trusted(false) {
        return Err(
            "macOS Accessibility permission (kTCCServiceAccessibility) is not granted for this binary; preserving recovery.json"
                .to_owned(),
        );
    }
    if entries.is_empty() {
        return Ok(MacOsRecoveryOutcome::default());
    }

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
    if monitors.is_empty() {
        monitors = wal_monitors.to_vec();
    }

    Ok(recover_macos_entries_parallel(entries, &monitors, timeout))
}

type SharedEngineSlot = Arc<Mutex<Option<Arc<MacOsEngine<LiveMacOsDriver>>>>>;

struct BuiltLiveEngine {
    pool: Arc<PidWorkerPool>,
    engine: Arc<MacOsEngine<LiveMacOsDriver>>,
    refresh_slot: SharedEngineSlot,
}

fn build_live_engine(
    start: MacOsRuntimeStart,
    macos_version: Option<(u32, u32)>,
    initial_monitors: Vec<MonitorInfo>,
    frontmost_pid: Arc<AtomicU32>,
) -> BuiltLiveEngine {
    let pool = Arc::new(PidWorkerPool::new(
        start.experimental_native_tabs,
        frontmost_pid,
    ));

    let replace_hotkeys_async = Arc::new(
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
    );

    let pool_for_refresh = Arc::clone(&pool);
    let engine_slot_for_refresh: Arc<Mutex<Option<Arc<MacOsEngine<LiveMacOsDriver>>>>> =
        Arc::new(Mutex::new(None));
    let engine_slot_clone = Arc::clone(&engine_slot_for_refresh);
    let self_pid = start.self_pid;
    let full_refresh_async = Arc::new(move |_epoch: u64| {
        let pool_ref = Arc::clone(&pool_for_refresh);
        let eng_slot = Arc::clone(&engine_slot_clone);
        DispatchQueue::main().exec_async(move || {
            if let Some(mtm_inner) = MainThreadMarker::new() {
                let raw = enumerate_nsscreens(mtm_inner);
                if let Some(eng) = eng_slot.lock().ok().and_then(|g| g.clone()) {
                    let _ = eng.on_display_reconfigured(&raw);
                }
                enumerate_all_regular_apps_on_main(self_pid, &pool_ref);
            }
        });
    });

    let driver = Arc::new(LiveMacOsDriver::new(
        Arc::clone(&pool),
        macos_version,
        replace_hotkeys_async,
        full_refresh_async,
    ));
    let engine = Arc::new(MacOsEngine::new(
        driver,
        start.clock,
        start.event_sink,
        MacOsEngineConfig {
            self_pid: start.self_pid,
            experimental_native_tabs: start.experimental_native_tabs,
            hidden_app_policy: start.hidden_app_policy,
            initial_monitors,
        },
    ));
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
    let initial_monitors = normalize_macos_monitors(&enumerate_nsscreens(mtm));
    let initial_frontmost = NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .and_then(|a| u32::try_from(a.processIdentifier()).ok())
        .unwrap_or(0);
    let frontmost_pid = Arc::new(AtomicU32::new(initial_frontmost));

    // 2. Construct Per-PID worker pool + async Main-Queue driver + pure `MacOsEngine`.
    let BuiltLiveEngine {
        pool,
        engine,
        refresh_slot: engine_slot_for_refresh,
    } = build_live_engine(
        start,
        macos_version,
        initial_monitors.clone(),
        Arc::clone(&frontmost_pid),
    );

    // 3. Install Main-Thread Carbon hotkey handler (`H3`, `M3`).
    let engine_for_hotkey = Arc::clone(&engine);
    let carbon = match CarbonHotkeyManager::install(Arc::new(move |binding_id, keymap_gen| {
        let _ = engine_for_hotkey.on_carbon_hotkey_fired(binding_id, keymap_gen);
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
            mouse_up_monitor: None,
            sigterm_source: None,
            sigint_source: None,
        });
    });

    // 4. Register shutdown orchestration closure (`C4` 6-step shutdown).
    let hooks_slot: Arc<Mutex<Option<ActiveShutdownHooks>>> = Arc::new(Mutex::new(None));
    let trigger_shutdown = build_shutdown_trigger(
        Arc::clone(&hooks_slot),
        Arc::clone(&pool),
        Arc::clone(&engine),
    );

    // 5. Hand live handle to `aero-daemon` BEFORE `ignore_termination_signals_for_gcd()` so the
    //    sibling `aerospaced-watchdog` spawns via Apple's `posix_spawn` fast path with `SIG_DFL` (`M6`).
    let live_handle = MacOsLiveHandle {
        engine: Arc::clone(&engine),
        initial_monitors,
        request_shutdown: Arc::clone(&trigger_shutdown),
    };
    let hooks = match on_ready(live_handle) {
        Ok(h) => h,
        Err(err) => {
            MAIN_THREAD_STATE.with(|cell| {
                if let Some(mut st) = cell.borrow_mut().take() {
                    st.teardown_all();
                }
            });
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

    // 7. Install GCD `SIGTERM`/`SIGINT` signal sources & Main-Thread NS observers (`C4`, `M6`).
    install_signals_and_observers(self_pid, &engine, &pool, frontmost_pid, &trigger_shutdown);

    // 8. Queue initial regular apps onto Per-PID workers BEFORE starting IPC / `after-startup-command` (`H1`).
    enumerate_all_regular_apps_on_main(self_pid, &pool);

    // 9. Start IPC server, shutdown bridge & `after-startup-command` now that `hooks_slot` is populated (`H1`).
    start_serving();
    app.run();

    MAIN_THREAD_STATE.with(|cell| {
        if let Some(mut st) = cell.borrow_mut().take() {
            st.teardown_all();
        }
    });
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
    trigger_shutdown: &Arc<dyn Fn() + Send + Sync>,
) {
    ignore_termination_signals_for_gcd();
    let sigterm_source = install_gcd_signal_source(libc::SIGTERM, Arc::clone(trigger_shutdown));
    let sigint_source = install_gcd_signal_source(libc::SIGINT, Arc::clone(trigger_shutdown));
    let observers = register_main_thread_observers(self_pid, engine, pool, frontmost_pid);
    MAIN_THREAD_STATE.with(|cell| {
        if let Some(ref mut st) = *cell.borrow_mut() {
            st.workspace_tokens = observers.workspace_tokens;
            st.distributed_tokens = observers.distributed_tokens;
            st.default_tokens = observers.default_tokens;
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
) -> Arc<dyn Fn() + Send + Sync> {
    let shutdown_started = Arc::new(AtomicBool::new(false));
    Arc::new(move || {
        if shutdown_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let hooks = hooks_slot.lock().ok().and_then(|mut slot| slot.take());
        let pool_ref = Arc::clone(&pool);
        let eng_ref = Arc::clone(&engine);
        let _ = std::thread::Builder::new()
            .name("macos-shutdown".to_owned())
            .spawn(move || {
                // C4 Steps 1–3: quiesce IPC + stop Brain without restore + await PlanCoordinator idle.
                let (quiesced_entries, finalize_cb) = match hooks {
                    Some(h) => ((h.quiesce_daemon)(), Some(h.finalize_after_restore)),
                    None => (Vec::new(), None),
                };

                // C4 Step 4a: tear down Main-Thread observers & Carbon hotkeys, and snapshot fresh
                // `NSScreen` work areas strictly on Main Queue.
                let (mon_tx, mon_rx) = mpsc::sync_channel::<Vec<MacOsRecoveryMonitor>>(1);
                DispatchQueue::main().exec_async(move || {
                    MAIN_THREAD_STATE.with(|cell| {
                        if let Some(mut st) = cell.borrow_mut().take() {
                            st.teardown_all();
                        }
                    });
                    let mons = MainThreadMarker::new()
                        .map(recovery_monitors_from_nsscreens)
                        .unwrap_or_default();
                    let _ = mon_tx.send(mons);
                });
                let mut monitors = mon_rx
                    .recv_timeout(Duration::from_millis(500))
                    .unwrap_or_default();
                if monitors.is_empty() {
                    monitors = eng_ref
                        .current_monitors()
                        .into_iter()
                        .map(|m| MacOsRecoveryMonitor {
                            display_id: m.id,
                            rect: m.work_area,
                            is_visible_work_area: true,
                        })
                        .collect();
                }
                if monitors.is_empty() {
                    monitors = cg_fallback_recovery_monitors();
                }

                // C4 Step 4b: mark all workers stopped BEFORE joining so no in-flight worker can
                // execute `exec_pid_hide` concurrently with Step 5 restore (`H1`).
                eng_ref.mark_all_stopped();
                pool_ref.shutdown_all(Duration::from_millis(1200));

                // C4 Step 5: run ONE bounded parallel idempotent restore pass (`1500 ms`).
                let outcome = recover_macos_entries_parallel(
                    &quiesced_entries,
                    &monitors,
                    Duration::from_millis(1500),
                );

                // C4 Step 6: conditionally delete WAL & write `b'C'` watchdog sentinel, drop
                // socket lock, and join Tokio runtime.
                if let Some(finalize) = finalize_cb {
                    finalize(outcome);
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
    mouse_up_monitor: Option<Retained<AnyObject>>,
}

fn register_main_thread_observers(
    self_pid: u32,
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
    pool: &Arc<PidWorkerPool>,
    frontmost_pid: Arc<AtomicU32>,
) -> RegisteredObservers {
    let mut workspace_tokens =
        register_workspace_app_observers(self_pid, engine, pool, frontmost_pid);
    workspace_tokens.extend(register_workspace_session_observers(engine));
    let distributed_tokens = register_distributed_screen_lock_observers(engine);
    let default_tokens = register_display_param_observer(engine);
    let mouse_up_monitor = {
        let eng_ref = Arc::clone(engine);
        let block = RcBlock::new(move |_ev: NonNull<NSEvent>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = eng_ref.on_left_mouse_up();
            }));
        });
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(NSEventMask::LeftMouseUp, &block)
    };
    RegisteredObservers {
        workspace_tokens,
        distributed_tokens,
        default_tokens,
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
                p1.enumerate_app(meta);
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
    let secure_input_seen = Arc::new(AtomicBool::new(false));
    ws_tokens.push(add_workspace_app_observer(&ws_nc, act_n, move |app| {
        if let Some(meta) = extract_running_app_meta(&app) {
            frontmost_pid.store(meta.pid, Ordering::Release);
            let secure = CarbonHotkeyManager::is_secure_input_enabled();
            if secure != secure_input_seen.swap(secure, Ordering::AcqRel) && secure {
                eprintln!(
                    "WARN: macOS Secure Event Input is active (e.g. password field); Carbon hotkeys may be temporarily paused"
                );
            }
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

fn register_workspace_session_observers(
    engine: &Arc<MacOsEngine<LiveMacOsDriver>>,
) -> Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
    let mut tokens = Vec::new();
    let ws_nc = NSWorkspace::sharedWorkspace().notificationCenter();
    // SAFETY: Static AppKit workspace notification constants.
    let lock_names = unsafe {
        [
            NSWorkspaceScreensDidSleepNotification,
            NSWorkspaceSessionDidResignActiveNotification,
        ]
    };
    for name in lock_names {
        let eng_ref = Arc::clone(engine);
        let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                eng_ref.on_session_locked();
            }));
        });
        // SAFETY: Static AppKit notification name; token stored for removal (`H2`).
        let tok = unsafe {
            ws_nc.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
        };
        tokens.push(tok);
    }

    // SAFETY: Static AppKit workspace notification constants.
    let unlock_names = unsafe {
        [
            NSWorkspaceScreensDidWakeNotification,
            NSWorkspaceSessionDidBecomeActiveNotification,
        ]
    };
    for name in unlock_names {
        let eng_ref = Arc::clone(engine);
        let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                eng_ref.on_session_unlocked();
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
) -> Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
    let dist_nc = NSDistributedNotificationCenter::defaultCenter();
    let mut tokens = Vec::with_capacity(2);
    {
        let eng_ref = Arc::clone(engine);
        let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                eng_ref.on_session_locked();
            }));
        });
        let name = NSString::from_str("com.apple.screenIsLocked");
        // SAFETY: Distributed notification registration; token stored for removal (`H2`).
        let tok = unsafe {
            dist_nc.addObserverForName_object_queue_usingBlock(Some(&name), None, None, &block)
        };
        tokens.push(tok);
    }
    {
        let eng_ref = Arc::clone(engine);
        let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                eng_ref.on_session_unlocked();
            }));
        });
        let name = NSString::from_str("com.apple.screenIsUnlocked");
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
) -> Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
    let def_nc = NSNotificationCenter::defaultCenter();
    let eng_ref = Arc::clone(engine);
    let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(mtm_inner) = MainThreadMarker::new() {
                let raw = enumerate_nsscreens(mtm_inner);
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
