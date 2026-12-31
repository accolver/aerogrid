#![allow(unsafe_code)]

//! Per-PID 512 KiB `CFRunLoop` worker pool & thread-local `AXUIElement` cache
//! (`TDD.md §7.2`, `C1`, `C3`, `C4`, `C5`, `H1`–`H4`, `M5`, `M9`, `L3`).
//!
//! Architectural guarantees:
//! - One isolated OS thread (512 KiB stack) per target application PID running `CFRunLoop::run()`,
//!   so a hung application (`1.0 s` AX timeout) NEVER blocks other apps, the Brain actor, or the
//!   macOS Main Thread.
//! - Worker thread startup performs ZERO cross-process AX IPC before signaling readiness (`C3`),
//!   installing `AXObserver` asynchronously inside its own `CFRunLoop` with bounded exponential
//!   retry backoff on `kAXErrorCannotComplete` (`H4`).
//! - Every `AXUIElement` and `AXObserver` for `pid` is created, cached, mutated, and torn down
//!   strictly inside `TLS_AX_STATE` on that PID's own worker thread (`C1`).
//! - `CFRunLoopSourceContext` and `CFRunLoopTimerContext` retain/release `Arc<WorkerShared>` via
//!   `CoreFoundation` `retain`/`release` callbacks (zero leaks, zero UAF, `H1`).
//! - Worker teardown force-restores `AXEnhancedUserInterface` (`H1`) and drops `AXObserver`
//!   strictly on the worker thread BEFORE `WorkerShared` exits scope (`H2`).
//! - Idle `.accessory`/`.prohibited` workers with zero managed windows self-reap after 30 s (`M9`).
//! - Every `extern "C-unwind" fn` wraps its body in `std::panic::catch_unwind` (`AGENTS.md §5.1`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use aero_classify::macos::{AxAttr, LOCK_SCREEN_BUNDLE_ID, MacosActivationPolicy};
use aero_platform::{NativeWindowStateOp, PlatformWindowHandle, Point, Rect, Size};
use objc2_application_services::{AXError, AXObserver, AXUIElement};
use objc2_core_foundation::{
    CFAbsoluteTimeGetCurrent, CFEqual, CFRetained, CFRunLoop, CFRunLoopSource,
    CFRunLoopSourceContext, CFRunLoopTimer, CFRunLoopTimerContext, CFString, Type as _,
    kCFRunLoopDefaultMode,
};

use crate::engine::{
    AppScan, DiscoveredMacOsWindow, LaunchScan, MacOsDiscoveryOutcome, PendingMacOsWindow,
};
use crate::eui::{AxCallResult, AxErrorCode};
use crate::native::ax::{
    ax_copy_bool_attr, ax_copy_focused_window_id, ax_copy_string_attr, ax_copy_windows,
    ax_dump_debug_info, ax_fetch_title, ax_get_eui, ax_get_frame, ax_press_close_button,
    ax_raise_and_make_main, ax_read_window_snapshot, ax_set_eui, ax_set_native_window_state,
    ax_set_position, ax_set_size, ax_window_id, is_left_mouse_button_down,
    new_app_element_with_timeout,
};
use crate::native::pid_exit::{PidExitWatcher, PidWatchError};
use crate::tabs::ObservedTabWindow;

/// Stack size for each Per-PID AX worker thread (`512 KiB`, `TDD.md §7.2`).
const PID_WORKER_STACK_BYTES: usize = 512 * 1024;
/// Bounded per-worker command queue cap so a hung app cannot grow memory unboundedly.
const MAX_WORKER_MESSAGES: usize = 256;
/// Distant-future timer interval (`~10 years`) keeping reusable timers alive until armed.
const IDLE_TIMER_FAR_FUTURE_SECS: f64 = 315_360_000.0;
/// Idle EUI restore delay (`100 ms`, `TDD.md §7.3.3`, `H1`).
const EUI_RESTORE_DELAY_SECS: f64 = 0.1;
/// Bounded exponential retry delays for `AXObserverAddNotification` `CannotComplete` (`H4`).
const OBS_RETRY_DELAYS_SECS: [f64; 5] = [0.1, 0.25, 0.5, 1.0, 1.0];
/// Idle reap timeout for `.accessory`/`.prohibited` workers holding zero windows (`30 s`, `M9`).
const IDLE_ACCESSORY_REAP_SECS: f64 = 30.0;

/// App-level metadata passed from Main-Thread `NSRunningApplication` into the Per-PID worker.
#[derive(Debug, Clone)]
pub(crate) struct AppMetadata {
    pub pid: u32,
    pub app_id: String,
    pub app_name: String,
    pub activation_policy: MacosActivationPolicy,
    pub is_hidden: bool,
}

/// Engine callbacks invoked from Per-PID worker threads (implemented by `MacOsEngine`).
pub(crate) trait PidWorkerEngineCallbacks: Send + Sync {
    fn drain_pid_worker(&self, pid: u32);
    fn sweep_pid_eui_restore(&self, pid: u32, force: bool) -> Option<Duration>;
    fn on_window_observed_if_alive(
        &self,
        win: PendingMacOsWindow,
        is_alive: &dyn Fn() -> bool,
    ) -> MacOsDiscoveryOutcome;
    fn register_deferred_window_on_worker_if_alive(
        &self,
        win: PendingMacOsWindow,
        is_alive: &dyn Fn() -> bool,
    ) -> bool;
    fn on_app_terminated(&self, pid: u32);
    fn is_window_tracked(&self, handle: PlatformWindowHandle) -> bool;
    fn on_window_destroyed(&self, pid: u32, handle: PlatformWindowHandle);
    fn on_main_window_changed(
        &self,
        pid: u32,
        curr_windows: &[ObservedTabWindow],
        active_main_wid: Option<u32>,
    ) -> bool;
    fn on_native_focus_changed(
        &self,
        handle: Option<PlatformWindowHandle>,
        explicit_user_click: bool,
    ) -> bool;
    fn on_window_geometry_observed(
        &self,
        handle: PlatformWindowHandle,
        rect: Rect,
        left_mouse_down: bool,
    );
    fn on_window_title_changed(&self, handle: PlatformWindowHandle, title: String);
    fn on_window_state_changed(
        &self,
        handle: PlatformWindowHandle,
        is_native_fullscreen: Option<bool>,
        is_minimized: Option<bool>,
    );
    fn on_app_hidden_state_changed(&self, pid: u32, is_app_hidden: bool);
}

/// Thread-safe handle to a worker thread's `CFRunLoop` (`CFRunLoopWakeUp` and `CFRunLoopStop`
/// are explicitly documented thread-safe by Apple `CoreFoundation`).
struct SendRunLoop(CFRetained<CFRunLoop>);

// SAFETY: Apple `CoreFoundation` documents `CFRunLoopWakeUp` and `CFRunLoopStop` as thread-safe
// across threads once the `CFRunLoop` is retained.
unsafe impl Send for SendRunLoop {}
// SAFETY: Only thread-safe `wake_up()` and `stop()` operations are called through `&SendRunLoop`.
unsafe impl Sync for SendRunLoop {}

/// Thread-safe handle to a worker's version-0 `CFRunLoopSource` (`CFRunLoopSourceSignal` is
/// documented thread-safe by Apple `CoreFoundation`).
struct SendRunLoopSource(CFRetained<CFRunLoopSource>);

// SAFETY: Apple `CoreFoundation` documents `CFRunLoopSourceSignal` as thread-safe across threads.
unsafe impl Send for SendRunLoopSource {}
// SAFETY: Only thread-safe `signal()` is called through `&SendRunLoopSource`.
unsafe impl Sync for SendRunLoopSource {}

enum WorkerMsg {
    RegisterDeferred(PendingMacOsWindow),
    EnumerateApp(AppMetadata, AppScan),
    AppActivated(AppMetadata),
    UpdateAppHidden(bool),
    SubscribeWindow(u32),
    UnsubscribeWindow(u32),
}

struct WorkerShared {
    pid: u32,
    worker_gen: u64,
    experimental_native_tabs: bool,
    frontmost_pid: Arc<AtomicU32>,
    pool_workers: Weak<Mutex<HashMap<u32, Arc<PidThreadHandle>>>>,
    watcher: Weak<PidExitWatcher>,
    engine: Weak<dyn PidWorkerEngineCallbacks>,
    stop_requested: AtomicBool,
    init_observer_pending: AtomicBool,
    drain_pending: AtomicBool,
    arm_eui_pending: AtomicBool,
    queue: Mutex<VecDeque<WorkerMsg>>,
}

struct ThreadLocalAxState {
    pid: u32,
    app: CFRetained<AXUIElement>,
    windows: HashMap<u32, CFRetained<AXUIElement>>,
    last_fullscreen: HashMap<u32, bool>,
    observer: Option<CFRetained<AXObserver>>,
    app_observer_installed: bool,
    app_observer_attempts: u8,
    pending_window_subs: HashMap<u32, u8>,
    /// Raw pointer to the worker thread's own `Arc<WorkerShared>` used as `AXObserver` `refcon`.
    /// Guaranteed valid for the entire lifetime of `ThreadLocalAxState` because `TLS_AX_STATE` is
    /// cleared and `observer` is torn down before `shared` drops in `pid_worker_thread_main` (`H2`).
    observer_refcon: *mut c_void,
    subscribed_windows: HashSet<u32>,
    destroyed_only_windows: HashSet<u32>,
    app_meta: Option<AppMetadata>,
    launch_scan: LaunchScan,
    eui_timer: Option<CFRetained<CFRunLoopTimer>>,
    maintenance_timer: Option<CFRetained<CFRunLoopTimer>>,
    accessory_idle_since: Option<Instant>,
    experimental_native_tabs: bool,
}

thread_local! {
    static TLS_AX_STATE: RefCell<Option<ThreadLocalAxState>> = const { RefCell::new(None) };
}

struct WorkerStartupReady {
    run_loop: SendRunLoop,
    wake_source: SendRunLoopSource,
}

struct PidThreadHandle {
    shared: Arc<WorkerShared>,
    run_loop: SendRunLoop,
    wake_source: SendRunLoopSource,
    done_rx: Mutex<mpsc::Receiver<()>>,
}

impl PidThreadHandle {
    fn wake(&self) {
        self.wake_source.0.signal();
        self.run_loop.0.wake_up();
    }

    fn request_stop(&self) {
        self.shared.stop_requested.store(true, Ordering::SeqCst);
        self.wake_source.0.signal();
        self.run_loop.0.stop();
        self.run_loop.0.wake_up();
    }

    fn push_msg(&self, msg: WorkerMsg) {
        if let Ok(mut q) = self.shared.queue.lock() {
            if q.len() >= MAX_WORKER_MESSAGES {
                let _ = q.pop_front();
            }
            q.push_back(msg);
        }
        self.wake();
    }
}

/// Manages all Per-PID 512 KiB `CFRunLoop` worker threads (`TDD.md §7.2`).
pub(crate) struct PidWorkerPool {
    experimental_native_tabs: bool,
    frontmost_pid: Arc<AtomicU32>,
    engine: Arc<Mutex<Weak<dyn PidWorkerEngineCallbacks>>>,
    workers: Arc<Mutex<HashMap<u32, Arc<PidThreadHandle>>>>,
    next_worker_gen: AtomicU64,
    watcher: Option<Arc<PidExitWatcher>>,
    /// Serializes `< 50 µs` local thread spawn (zero AX IPC, `C3`) so duplicate threads are never spawned.
    spawn_lock: Mutex<()>,
    shutting_down: AtomicBool,
}

impl std::fmt::Debug for PidWorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.workers.lock().map_or(0, |w| w.len());
        f.debug_struct("PidWorkerPool")
            .field("active_workers", &count)
            .field("watcher_active", &self.watcher.is_some())
            .field("shutting_down", &self.shutting_down.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl PidWorkerPool {
    #[must_use]
    pub(crate) fn new(experimental_native_tabs: bool, frontmost_pid: Arc<AtomicU32>) -> Self {
        let engine: Arc<Mutex<Weak<dyn PidWorkerEngineCallbacks>>> =
            Arc::new(Mutex::new(Weak::<DummyEngine>::new()));
        let workers: Arc<Mutex<HashMap<u32, Arc<PidThreadHandle>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let cb_workers = Arc::downgrade(&workers);
        let cb_engine = Arc::clone(&engine);
        let watcher = match PidExitWatcher::spawn(Arc::new(move |pid, worker_gen| {
            handle_kernel_pid_exit(&cb_workers, &cb_engine, pid, worker_gen);
        })) {
            Ok(w) => Some(Arc::new(w)),
            Err(err) => {
                eprintln!(
                    "aerogrid: WARN: kqueue pid-exit-watcher unavailable ({err}); \
                     falling back to NSWorkspace termination notifications"
                );
                None
            }
        };

        Self {
            experimental_native_tabs,
            frontmost_pid,
            engine,
            workers,
            next_worker_gen: AtomicU64::new(1),
            watcher,
            spawn_lock: Mutex::new(()),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub(crate) fn attach_engine(&self, engine: Weak<dyn PidWorkerEngineCallbacks>) {
        if let Ok(mut slot) = self.engine.lock() {
            *slot = engine;
        }
    }

    fn ensure_worker(&self, pid: u32) -> Option<Arc<PidThreadHandle>> {
        if pid == 0 || self.shutting_down.load(Ordering::SeqCst) {
            return None;
        }
        if let Ok(map) = self.workers.lock() {
            if let Some(existing) = map.get(&pid) {
                if !existing.shared.stop_requested.load(Ordering::Acquire) {
                    return Some(Arc::clone(existing));
                }
            }
        }
        let mut exited_handle: Option<Arc<PidThreadHandle>> = None;
        let result = {
            let _spawn_guard = self.spawn_lock.lock().ok()?;
            if self.shutting_down.load(Ordering::SeqCst) {
                return None;
            }
            if let Ok(map) = self.workers.lock() {
                if let Some(existing) = map.get(&pid) {
                    if !existing.shared.stop_requested.load(Ordering::Acquire) {
                        return Some(Arc::clone(existing));
                    }
                }
            }
            let engine = self.engine.lock().ok()?.clone();
            let worker_gen = self.next_worker_gen.fetch_add(1, Ordering::Relaxed);
            let watcher_weak = self.watcher.as_ref().map_or_else(Weak::new, Arc::downgrade);
            // Zero cross-process AX IPC happens during thread creation (`< 50 µs`, `C3`).
            let spawned = spawn_pid_worker_thread(
                pid,
                worker_gen,
                self.experimental_native_tabs,
                Arc::clone(&self.frontmost_pid),
                Arc::downgrade(&self.workers),
                watcher_weak,
                engine,
            )?;
            let mut map = self.workers.lock().ok()?;
            if self.shutting_down.load(Ordering::SeqCst) {
                drop(map);
                spawned.request_stop();
                return None;
            }
            map.insert(pid, Arc::clone(&spawned));
            // Arm `EVFILT_PROC | NOTE_EXIT` strictly while holding `self.workers` so `watch` and
            // `unwatch` are serialized per PID and `NOTE_EXIT` cannot race ahead of `map.insert`.
            if let Some(ref watcher) = self.watcher {
                if let Err(PidWatchError::ProcessExited) = watcher.watch(pid, worker_gen) {
                    if map
                        .get(&pid)
                        .is_some_and(|h| h.shared.worker_gen == worker_gen)
                    {
                        let _ = map.remove(&pid);
                    }
                    exited_handle = Some(spawned);
                    None
                } else {
                    drop(map);
                    spawned.wake();
                    Some(spawned)
                }
            } else {
                drop(map);
                spawned.wake();
                Some(spawned)
            }
        };
        // Both `self.workers` and `self.spawn_lock` are dropped before notifying the engine.
        if let Some(dead) = exited_handle {
            dead.request_stop();
            if let Some(eng) = self.engine.lock().ok().and_then(|w| w.upgrade()) {
                eng.on_app_terminated(pid);
            }
            return None;
        }
        result
    }

    pub(crate) fn schedule_drain(&self, pid: u32) -> bool {
        let Some(handle) = self.ensure_worker(pid) else {
            return false;
        };
        if !handle.shared.drain_pending.swap(true, Ordering::SeqCst) {
            handle.wake();
        }
        true
    }

    pub(crate) fn arm_eui_timer(&self, pid: u32) {
        let Some(handle) = self.workers.lock().ok().and_then(|m| m.get(&pid).cloned()) else {
            return;
        };
        if !handle.shared.arm_eui_pending.swap(true, Ordering::SeqCst) {
            handle.wake();
        }
    }

    pub(crate) fn schedule_deferred_registration(&self, win: PendingMacOsWindow) -> bool {
        if win.window.app_id == LOCK_SCREEN_BUNDLE_ID {
            return false;
        }
        let Some(handle) = self.ensure_worker(win.window.pid) else {
            return false;
        };
        handle.push_msg(WorkerMsg::RegisterDeferred(win));
        true
    }

    pub(crate) fn enumerate_app(&self, meta: AppMetadata) {
        self.queue_scan(meta, AppScan::Inventory);
    }

    pub(crate) fn on_app_launched(&self, meta: AppMetadata) {
        self.queue_scan(meta, AppScan::Launch);
    }

    fn queue_scan(&self, meta: AppMetadata, source: AppScan) {
        if meta.app_id == LOCK_SCREEN_BUNDLE_ID {
            return;
        }
        if let Some(handle) = self.ensure_worker(meta.pid) {
            handle.push_msg(WorkerMsg::EnumerateApp(meta, source));
        }
    }

    /// Handles `NSWorkspaceDidActivateApplicationNotification` (`C4`, `M9`).
    pub(crate) fn on_app_activated(&self, meta: AppMetadata) {
        if meta.app_id == LOCK_SCREEN_BUNDLE_ID {
            return;
        }
        if let Some(handle) = self.ensure_worker(meta.pid) {
            handle.push_msg(WorkerMsg::AppActivated(meta));
        }
    }

    pub(crate) fn update_app_hidden(&self, pid: u32, is_hidden: bool) {
        if let Some(handle) = self.workers.lock().ok().and_then(|m| m.get(&pid).cloned()) {
            handle.push_msg(WorkerMsg::UpdateAppHidden(is_hidden));
        }
    }

    pub(crate) fn subscribe_window(&self, pid: u32, wid: u32) {
        let ran_inline = with_tls_state(pid, |state| {
            subscribe_window_in_tls(state, wid);
        });
        if ran_inline.is_some() {
            return;
        }
        if let Some(handle) = self.ensure_worker(pid) {
            handle.push_msg(WorkerMsg::SubscribeWindow(wid));
        }
    }

    pub(crate) fn unsubscribe_window(&self, pid: u32, wid: u32) {
        let ran_inline = with_tls_state(pid, |state| {
            unsubscribe_window_in_tls(state, wid);
        });
        if ran_inline.is_some() {
            return;
        }
        if let Some(handle) = self.workers.lock().ok().and_then(|m| m.get(&pid).cloned()) {
            handle.push_msg(WorkerMsg::UnsubscribeWindow(wid));
        }
    }

    pub(crate) fn stop_pid(&self, pid: u32) {
        let removed = self.workers.lock().ok().and_then(|mut m| {
            let entry = m.remove(&pid);
            if entry.is_some()
                && let Some(ref watcher) = self.watcher
            {
                watcher.unwatch(pid);
            }
            entry
        });
        if let Some(handle) = removed {
            handle.request_stop();
        }
    }

    /// Signals every Per-PID worker and the kernel exit watcher to stop simultaneously and waits
    /// up to `timeout` for clean teardown (including forced EUI restoration) so clean shutdown
    /// (`C4`, `H1`) is bounded.
    pub(crate) fn shutdown_all(&self, timeout: Duration) -> bool {
        self.shutting_down.store(true, Ordering::SeqCst);
        let Ok(all) = self.workers.lock().map(|mut m| {
            let drained: Vec<_> = m.drain().collect();
            if let Some(ref watcher) = self.watcher {
                for &(pid, _) in &drained {
                    watcher.unwatch(pid);
                }
            }
            drained.into_iter().map(|(_, h)| h).collect::<Vec<_>>()
        }) else {
            return false;
        };
        for handle in &all {
            handle.request_stop();
        }
        let deadline = Instant::now() + timeout;
        let watcher_ok = self
            .watcher
            .as_ref()
            .is_none_or(|watcher| watcher.shutdown(deadline));
        if !watcher_ok {
            return false;
        }
        for handle in &all {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || !handle
                    .done_rx
                    .lock()
                    .is_ok_and(|rx| rx.recv_timeout(remaining).is_ok())
            {
                return false;
            }
        }
        true
    }
}

fn handle_kernel_pid_exit(
    workers_weak: &Weak<Mutex<HashMap<u32, Arc<PidThreadHandle>>>>,
    engine_slot: &Arc<Mutex<Weak<dyn PidWorkerEngineCallbacks>>>,
    pid: u32,
    worker_gen: u64,
) {
    let Some(workers_arc) = workers_weak.upgrade() else {
        return;
    };
    let removed = workers_arc.lock().ok().and_then(|mut map| {
        if map
            .get(&pid)
            .is_some_and(|h| h.shared.worker_gen == worker_gen)
        {
            map.remove(&pid)
        } else {
            None
        }
    });
    let Some(handle) = removed else {
        return;
    };
    handle.request_stop();
    if let Some(eng) = engine_slot.lock().ok().and_then(|w| w.upgrade()) {
        eng.on_app_terminated(pid);
    }
}

/// Dummy zero-sized type used strictly to initialize an empty `Weak<dyn PidWorkerEngineCallbacks>`.
struct DummyEngine;

impl PidWorkerEngineCallbacks for DummyEngine {
    fn drain_pid_worker(&self, _pid: u32) {}
    fn sweep_pid_eui_restore(&self, _pid: u32, _force: bool) -> Option<Duration> {
        None
    }
    fn on_window_observed_if_alive(
        &self,
        _win: PendingMacOsWindow,
        _is_alive: &dyn Fn() -> bool,
    ) -> MacOsDiscoveryOutcome {
        MacOsDiscoveryOutcome::Ignored
    }
    fn register_deferred_window_on_worker_if_alive(
        &self,
        _win: PendingMacOsWindow,
        _is_alive: &dyn Fn() -> bool,
    ) -> bool {
        false
    }
    fn on_app_terminated(&self, _pid: u32) {}
    fn is_window_tracked(&self, _handle: PlatformWindowHandle) -> bool {
        false
    }
    fn on_window_destroyed(&self, _pid: u32, _handle: PlatformWindowHandle) {}
    fn on_main_window_changed(
        &self,
        _pid: u32,
        _curr_windows: &[ObservedTabWindow],
        _active_main_wid: Option<u32>,
    ) -> bool {
        false
    }
    fn on_native_focus_changed(
        &self,
        _handle: Option<PlatformWindowHandle>,
        _explicit_user_click: bool,
    ) -> bool {
        false
    }
    fn on_window_geometry_observed(
        &self,
        _handle: PlatformWindowHandle,
        _rect: Rect,
        _left_mouse_down: bool,
    ) {
    }
    fn on_window_title_changed(&self, _handle: PlatformWindowHandle, _title: String) {}
    fn on_window_state_changed(
        &self,
        _handle: PlatformWindowHandle,
        _is_native_fullscreen: Option<bool>,
        _is_minimized: Option<bool>,
    ) {
    }
    fn on_app_hidden_state_changed(&self, _pid: u32, _is_app_hidden: bool) {}
}

fn spawn_pid_worker_thread(
    pid: u32,
    worker_gen: u64,
    experimental_native_tabs: bool,
    frontmost_pid: Arc<AtomicU32>,
    pool_workers: Weak<Mutex<HashMap<u32, Arc<PidThreadHandle>>>>,
    watcher: Weak<PidExitWatcher>,
    engine: Weak<dyn PidWorkerEngineCallbacks>,
) -> Option<Arc<PidThreadHandle>> {
    let shared = Arc::new(WorkerShared {
        pid,
        worker_gen,
        experimental_native_tabs,
        frontmost_pid,
        pool_workers,
        watcher,
        engine,
        stop_requested: AtomicBool::new(false),
        init_observer_pending: AtomicBool::new(true),
        drain_pending: AtomicBool::new(false),
        arm_eui_pending: AtomicBool::new(false),
        queue: Mutex::new(VecDeque::new()),
    });
    let thread_shared = Arc::clone(&shared);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<WorkerStartupReady>>(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

    let builder = std::thread::Builder::new()
        .name(format!("ax-pid-{pid}"))
        .stack_size(PID_WORKER_STACK_BYTES);
    if builder
        .spawn(move || {
            pid_worker_thread_main(&thread_shared, &ready_tx);
            let _ = done_tx.send(());
        })
        .is_err()
    {
        return None;
    }

    let ready = ready_rx.recv().ok()??;
    Some(Arc::new(PidThreadHandle {
        shared,
        run_loop: ready.run_loop,
        wake_source: ready.wake_source,
        done_rx: Mutex::new(done_rx),
    }))
}

// SAFETY: `CFRunLoopTimerCallBack` expects a C-ABI function pointer; all callbacks passed here
// wrap their bodies in `std::panic::catch_unwind` and validate non-null `info` pointers.
type WorkerTimerCallback = unsafe extern "C-unwind" fn(*mut CFRunLoopTimer, *mut c_void);

fn create_worker_timer(
    shared: &Arc<WorkerShared>,
    cb: WorkerTimerCallback,
) -> Option<CFRetained<CFRunLoopTimer>> {
    let mut timer_ctx = CFRunLoopTimerContext {
        version: 0,
        info: Arc::as_ptr(shared).cast_mut().cast::<c_void>(),
        retain: Some(worker_arc_retain_cb),
        release: Some(worker_arc_release_cb),
        copyDescription: None,
    };
    let far_future = CFAbsoluteTimeGetCurrent() + IDLE_TIMER_FAR_FUTURE_SECS;
    // SAFETY: `timer_ctx` retains/releases `Arc<WorkerShared>` via CF callbacks; `cb` catches panics.
    unsafe {
        CFRunLoopTimer::new(
            None,
            far_future,
            IDLE_TIMER_FAR_FUTURE_SECS,
            0,
            0,
            Some(cb),
            &raw mut timer_ctx,
        )
    }
}

fn pid_worker_thread_main(
    shared: &Arc<WorkerShared>,
    ready_tx: &mpsc::SyncSender<Option<WorkerStartupReady>>,
) {
    let pid = shared.pid;
    let Some(app) = new_app_element_with_timeout(pid) else {
        let _ = ready_tx.send(None);
        return;
    };
    let Some(run_loop) = CFRunLoop::current() else {
        let _ = ready_tx.send(None);
        return;
    };

    let mut src_ctx = CFRunLoopSourceContext {
        version: 0,
        info: Arc::as_ptr(shared).cast_mut().cast::<c_void>(),
        retain: Some(worker_arc_retain_cb),
        release: Some(worker_arc_release_cb),
        copyDescription: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(worker_wake_perform_cb),
    };
    // SAFETY: `src_ctx` retains/releases `Arc<WorkerShared>` via CF callbacks for `wake_source`'s lifetime.
    let Some(wake_source) = (unsafe { CFRunLoopSource::new(None, 0, &raw mut src_ctx) }) else {
        let _ = ready_tx.send(None);
        return;
    };

    let eui_timer = create_worker_timer(shared, worker_eui_timer_cb);
    let maintenance_timer = create_worker_timer(shared, worker_maintenance_timer_cb);

    // SAFETY: `kCFRunLoopDefaultMode` is a static `CoreFoundation` run-loop mode constant.
    let default_mode = unsafe { kCFRunLoopDefaultMode };
    run_loop.add_source(Some(&wake_source), default_mode);
    if let Some(ref timer) = eui_timer {
        run_loop.add_timer(Some(timer), default_mode);
    }
    if let Some(ref timer) = maintenance_timer {
        run_loop.add_timer(Some(timer), default_mode);
    }

    TLS_AX_STATE.with(|cell| {
        *cell.borrow_mut() = Some(ThreadLocalAxState {
            pid,
            app,
            windows: HashMap::new(),
            last_fullscreen: HashMap::new(),
            observer: None,
            app_observer_installed: false,
            app_observer_attempts: 0,
            pending_window_subs: HashMap::new(),
            observer_refcon: Arc::as_ptr(shared).cast_mut().cast::<c_void>(),
            subscribed_windows: HashSet::new(),
            destroyed_only_windows: HashSet::new(),
            app_meta: None,
            launch_scan: LaunchScan::default(),
            eui_timer,
            maintenance_timer,
            accessory_idle_since: None,
            experimental_native_tabs: shared.experimental_native_tabs,
        });
    });

    // Signal readiness BEFORE any cross-process `AXObserver` RPCs so callers never block on hung apps (`C3`).
    let _ = ready_tx.send(Some(WorkerStartupReady {
        run_loop: SendRunLoop(run_loop.clone()),
        wake_source: SendRunLoopSource(wake_source.clone()),
    }));

    while !shared.stop_requested.load(Ordering::SeqCst) {
        CFRunLoop::run();
    }

    teardown_pid_worker_tls(shared, &run_loop);
    run_loop.remove_source(Some(&wake_source), default_mode);
    wake_source.invalidate();
}

fn teardown_pid_worker_tls(shared: &Arc<WorkerShared>, run_loop: &CFRunLoop) {
    // Force-restore `AXEnhancedUserInterface = true` on this worker BEFORE dropping TLS (`H1`).
    if let Some(eng) = shared.engine.upgrade() {
        let _ = eng.sweep_pid_eui_restore(shared.pid, true);
    }
    // SAFETY: `kCFRunLoopDefaultMode` is a static `CoreFoundation` run-loop mode constant.
    let default_mode = unsafe { kCFRunLoopDefaultMode };
    TLS_AX_STATE.with(|cell| {
        if let Some(mut state) = cell.borrow_mut().take() {
            if let Some(ref timer) = state.eui_timer {
                timer.invalidate();
            }
            if let Some(ref timer) = state.maintenance_timer {
                timer.invalidate();
            }
            if let Some(ref obs) = state.observer {
                teardown_observer_notifications(
                    obs,
                    &state.app,
                    &state.windows,
                    &state.subscribed_windows,
                    &state.destroyed_only_windows,
                );
                // SAFETY: Removing and invalidating `obs`'s run-loop source on this worker thread
                // guarantees zero further `ax_observer_callback` invocations before `obs` drops (`H2`).
                let obs_src = unsafe { obs.run_loop_source() };
                run_loop.remove_source(Some(&obs_src), default_mode);
                obs_src.invalidate();
            }
            state.observer = None;
            state.windows.clear();
            state.last_fullscreen.clear();
            state.subscribed_windows.clear();
            state.destroyed_only_windows.clear();
            state.pending_window_subs.clear();
        }
    });
}

const APP_AX_NOTIFICATIONS: &[&str] = &[
    "AXWindowCreated",
    "AXFocusedWindowChanged",
    "AXMainWindowChanged",
    "AXApplicationHidden",
    "AXApplicationShown",
];

const WINDOW_AX_NOTIFICATIONS: &[&str] = &[
    "AXUIElementDestroyed",
    "AXWindowMoved",
    "AXWindowResized",
    "AXTitleChanged",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
];

fn is_ax_sub_ok(err: AXError) -> bool {
    err == AXError::Success || err == AXError::NotificationAlreadyRegistered
}

fn arm_maintenance_timer_in_tls(state: &ThreadLocalAxState, delay_secs: f64) {
    if let Some(ref timer) = state.maintenance_timer {
        timer.set_next_fire_date(CFAbsoluteTimeGetCurrent() + delay_secs);
    }
}

/// Installs the per-PID `AXObserver` asynchronously inside the worker's `CFRunLoop`, scheduling
/// bounded exponential backoff retries on transient `kAXErrorCannotComplete` (`C3`, `H4`).
fn ensure_app_observer_in_tls(state: &mut ThreadLocalAxState) {
    if state.app_observer_installed || state.observer_refcon.is_null() {
        return;
    }
    if state.observer.is_none() {
        let Ok(pid_i32) = libc::pid_t::try_from(state.pid) else {
            return;
        };
        let mut raw_obs: *mut AXObserver = std::ptr::null_mut();
        // SAFETY: Creates `AXObserver` delivering callbacks synchronously on this worker's run loop.
        let err = unsafe {
            AXObserver::create(
                pid_i32,
                Some(ax_observer_callback),
                NonNull::from(&mut raw_obs),
            )
        };
        if err != AXError::Success {
            if err == AXError::CannotComplete {
                schedule_app_observer_retry(state);
            }
            return;
        }
        let Some(nn) = NonNull::new(raw_obs) else {
            return;
        };
        // SAFETY: `AXObserverCreate` follows the Create Rule (+1 ref).
        let obs = unsafe { CFRetained::from_raw(nn) };
        if let Some(rl) = CFRunLoop::current() {
            // SAFETY: `AXObserverGetRunLoopSource` returns a valid source owned by `obs`.
            let obs_src = unsafe { obs.run_loop_source() };
            // SAFETY: Static `CoreFoundation` default mode constant.
            let default_mode = unsafe { kCFRunLoopDefaultMode };
            rl.add_source(Some(&obs_src), default_mode);
        }
        state.observer = Some(obs);
    }

    let Some(ref obs) = state.observer else {
        return;
    };
    let mut needs_retry = false;
    for notif in APP_AX_NOTIFICATIONS {
        let cf_notif = CFString::from_str(notif);
        // SAFETY: `state.observer_refcon` points to the worker's `WorkerShared`, strictly kept
        // alive until after `obs` is torn down and dropped (`H2`).
        let err = unsafe { obs.add_notification(&state.app, &cf_notif, state.observer_refcon) };
        if !is_ax_sub_ok(err) && err == AXError::CannotComplete {
            needs_retry = true;
        }
    }
    if needs_retry {
        schedule_app_observer_retry(state);
    } else {
        state.app_observer_installed = true;
    }
}

fn schedule_app_observer_retry(state: &mut ThreadLocalAxState) {
    let idx = usize::from(state.app_observer_attempts);
    if idx < OBS_RETRY_DELAYS_SECS.len() {
        state.app_observer_attempts = state.app_observer_attempts.saturating_add(1);
        arm_maintenance_timer_in_tls(state, OBS_RETRY_DELAYS_SECS[idx]);
    }
}

fn teardown_observer_notifications(
    obs: &AXObserver,
    app: &AXUIElement,
    windows: &HashMap<u32, CFRetained<AXUIElement>>,
    subscribed: &HashSet<u32>,
    destroyed_only: &HashSet<u32>,
) {
    for &wid in subscribed {
        if let Some(win) = windows.get(&wid) {
            for notif in WINDOW_AX_NOTIFICATIONS {
                let cf_notif = CFString::from_str(notif);
                // SAFETY: Removes previously added window AX notification on worker thread.
                unsafe {
                    let _ = obs.remove_notification(win, &cf_notif);
                }
            }
        }
    }
    let destroy_cf = CFString::from_str("AXUIElementDestroyed");
    for &wid in destroyed_only {
        if let Some(win) = windows.get(&wid) {
            // SAFETY: Removes Stage-0 destroy-only AX notification on worker thread.
            unsafe {
                let _ = obs.remove_notification(win, &destroy_cf);
            }
        }
    }
    for notif in APP_AX_NOTIFICATIONS {
        let cf_notif = CFString::from_str(notif);
        // SAFETY: Removes previously added app AX notification on worker thread.
        unsafe {
            let _ = obs.remove_notification(app, &cf_notif);
        }
    }
}

fn subscribe_destroyed_only_in_tls(state: &mut ThreadLocalAxState, wid: u32) {
    if state.subscribed_windows.contains(&wid)
        || state.destroyed_only_windows.contains(&wid)
        || state.observer_refcon.is_null()
    {
        return;
    }
    ensure_app_observer_in_tls(state);
    let Some(win) = lookup_or_refresh_window_in_tls(state, wid) else {
        return;
    };
    let Some(ref obs) = state.observer else {
        return;
    };
    let cf_notif = CFString::from_str("AXUIElementDestroyed");
    // SAFETY: `observer_refcon` outlives `obs` per ordered teardown (`H2`).
    let err = unsafe { obs.add_notification(&win, &cf_notif, state.observer_refcon) };
    if is_ax_sub_ok(err) {
        state.destroyed_only_windows.insert(wid);
    }
}

fn subscribe_window_in_tls(state: &mut ThreadLocalAxState, wid: u32) {
    if state.subscribed_windows.contains(&wid) || state.observer_refcon.is_null() {
        return;
    }
    ensure_app_observer_in_tls(state);
    let Some(win) = lookup_or_refresh_window_in_tls(state, wid) else {
        return;
    };
    let Some(ref obs) = state.observer else {
        schedule_window_sub_retry(state, wid);
        return;
    };
    let mut needs_retry = false;
    let mut any_ok = false;
    for notif in WINDOW_AX_NOTIFICATIONS {
        let cf_notif = CFString::from_str(notif);
        // SAFETY: `state.observer_refcon` points to the worker's `Arc<WorkerShared>`, which
        // strictly outlives `state.observer` (removed and dropped before thread exit, `H2`).
        let err = unsafe { obs.add_notification(&win, &cf_notif, state.observer_refcon) };
        if is_ax_sub_ok(err) {
            any_ok = true;
        } else if err == AXError::CannotComplete {
            needs_retry = true;
        }
    }
    if needs_retry {
        schedule_window_sub_retry(state, wid);
    } else if any_ok {
        state.destroyed_only_windows.remove(&wid);
        state.pending_window_subs.remove(&wid);
        state.subscribed_windows.insert(wid);
    }
}

fn schedule_window_sub_retry(state: &mut ThreadLocalAxState, wid: u32) {
    let attempts = state.pending_window_subs.entry(wid).or_insert(0);
    let idx = usize::from(*attempts);
    if idx < OBS_RETRY_DELAYS_SECS.len() {
        *attempts = attempts.saturating_add(1);
        arm_maintenance_timer_in_tls(state, OBS_RETRY_DELAYS_SECS[idx]);
    } else {
        state.pending_window_subs.remove(&wid);
    }
}

fn unsubscribe_window_in_tls(state: &mut ThreadLocalAxState, wid: u32) {
    let was_full = state.subscribed_windows.remove(&wid);
    let was_destroy_only = state.destroyed_only_windows.remove(&wid);
    state.pending_window_subs.remove(&wid);
    state.last_fullscreen.remove(&wid);
    if let (Some(obs), Some(win)) = (&state.observer, state.windows.get(&wid)) {
        if was_full {
            for notif in WINDOW_AX_NOTIFICATIONS {
                let cf_notif = CFString::from_str(notif);
                // SAFETY: Removes per-window AX notifications on the owning worker thread.
                unsafe {
                    let _ = obs.remove_notification(win, &cf_notif);
                }
            }
        } else if was_destroy_only {
            let cf_notif = CFString::from_str("AXUIElementDestroyed");
            // SAFETY: Removes Stage-0 destroy-only notification on the owning worker thread.
            unsafe {
                let _ = obs.remove_notification(win, &cf_notif);
            }
        }
    }
    state.windows.remove(&wid);
    maybe_arm_accessory_idle_reap(state);
}

fn maybe_arm_accessory_idle_reap(state: &mut ThreadLocalAxState) {
    let is_accessory_or_prohibited = state
        .app_meta
        .as_ref()
        .is_some_and(|m| m.activation_policy != MacosActivationPolicy::Regular);
    if is_accessory_or_prohibited && state.windows.is_empty() {
        if state.accessory_idle_since.is_none() {
            state.accessory_idle_since = Some(Instant::now());
            arm_maintenance_timer_in_tls(state, IDLE_ACCESSORY_REAP_SECS);
        }
    } else {
        state.accessory_idle_since = None;
    }
}

fn lookup_or_refresh_window_in_tls(
    state: &mut ThreadLocalAxState,
    wid: u32,
) -> Option<CFRetained<AXUIElement>> {
    if let Some(cached) = state.windows.get(&wid) {
        return Some(cached.clone());
    }
    let fresh = ax_copy_windows(&state.app);
    for (w, elem) in fresh {
        if w == wid {
            state.windows.insert(w, elem);
            break;
        }
    }
    state.windows.get(&wid).cloned()
}

fn with_tls_state<R>(pid: u32, f: impl FnOnce(&mut ThreadLocalAxState) -> R) -> Option<R> {
    TLS_AX_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        if state.pid != pid {
            return None;
        }
        Some(f(state))
    })
}

/// Executes a closure against the current Per-PID worker's thread-local `AXUIElement` app/window cache.
///
/// Strictly asserts we are executing on `pid`'s own worker thread (`C1`).
pub(crate) fn tls_ax_get_eui(pid: u32) -> AxCallResult<bool> {
    with_tls_state(pid, |st| ax_get_eui(&st.app))
        .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

pub(crate) fn tls_ax_set_eui(pid: u32, enabled: bool) -> AxCallResult<()> {
    with_tls_state(pid, |st| ax_set_eui(&st.app, enabled))
        .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

pub(crate) fn tls_ax_set_size(
    pid: u32,
    handle: PlatformWindowHandle,
    size: Size,
) -> AxCallResult<()> {
    let Ok(wid) = u32::try_from(handle.0) else {
        return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
    };
    with_tls_state(pid, |st| {
        let Some(win) = lookup_or_refresh_window_in_tls(st, wid) else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_set_size(&win, size)
    })
    .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

pub(crate) fn tls_ax_set_position(
    pid: u32,
    handle: PlatformWindowHandle,
    origin: Point,
) -> AxCallResult<()> {
    let Ok(wid) = u32::try_from(handle.0) else {
        return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
    };
    with_tls_state(pid, |st| {
        let Some(win) = lookup_or_refresh_window_in_tls(st, wid) else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_set_position(&win, origin)
    })
    .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

pub(crate) fn tls_ax_get_frame(pid: u32, handle: PlatformWindowHandle) -> AxCallResult<Rect> {
    let Ok(wid) = u32::try_from(handle.0) else {
        return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
    };
    with_tls_state(pid, |st| {
        let Some(win) = lookup_or_refresh_window_in_tls(st, wid) else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_get_frame(&win)
    })
    .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

pub(crate) fn tls_ax_raise_and_make_main(
    pid: u32,
    handle: PlatformWindowHandle,
) -> AxCallResult<()> {
    let Ok(wid) = u32::try_from(handle.0) else {
        return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
    };
    with_tls_state(pid, |st| {
        let Some(win) = lookup_or_refresh_window_in_tls(st, wid) else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_raise_and_make_main(&win)
    })
    .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

pub(crate) fn tls_ax_close_window(
    pid: u32,
    handle: PlatformWindowHandle,
    quit_if_last: bool,
) -> (AxCallResult<bool>, bool) {
    let Ok(wid) = u32::try_from(handle.0) else {
        return (AxCallResult::err(AxErrorCode::InvalidUIElement, 0), false);
    };
    with_tls_state(pid, |st| {
        let fresh = ax_copy_windows(&st.app);
        let should_quit = quit_if_last && fresh.len() <= 1;
        if should_quit {
            return (AxCallResult::ok(true, 0), true);
        }
        let target = fresh
            .into_iter()
            .find_map(|(w, elem)| (w == wid).then_some(elem))
            .or_else(|| st.windows.get(&wid).cloned());
        let Some(win) = target else {
            return (AxCallResult::err(AxErrorCode::InvalidUIElement, 0), false);
        };
        (ax_press_close_button(&win), false)
    })
    .unwrap_or_else(|| (AxCallResult::err(AxErrorCode::Failure(-25200), 0), false))
}

pub(crate) fn tls_ax_fetch_title(
    pid: u32,
    handle: PlatformWindowHandle,
) -> AxCallResult<Option<String>> {
    let Ok(wid) = u32::try_from(handle.0) else {
        return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
    };
    with_tls_state(pid, |st| {
        let Some(win) = lookup_or_refresh_window_in_tls(st, wid) else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_fetch_title(&win)
    })
    .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

pub(crate) fn tls_ax_dump_debug(pid: u32, handle: PlatformWindowHandle) -> AxCallResult<String> {
    let Ok(wid) = u32::try_from(handle.0) else {
        return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
    };
    with_tls_state(pid, |st| {
        let Some(win) = lookup_or_refresh_window_in_tls(st, wid) else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_dump_debug_info(&win, pid, wid)
    })
    .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

pub(crate) fn tls_minimized(pid: u32, handle: PlatformWindowHandle) -> Option<bool> {
    let wid = u32::try_from(handle.0).ok()?;
    with_tls_state(pid, |st| {
        let win = lookup_or_refresh_window_in_tls(st, wid)?;
        ax_copy_bool_attr(&win, "AXMinimized").value.ok()
    })
    .flatten()
}

pub(crate) fn tls_manager_minimize(pid: u32, handle: PlatformWindowHandle, desired: bool) -> bool {
    let Ok(wid) = u32::try_from(handle.0) else {
        return false;
    };
    with_tls_state(pid, |st| {
        lookup_or_refresh_window_in_tls(st, wid)
            .is_some_and(|win| super::ax::manager_minimize(&win, desired))
    })
    .unwrap_or(false)
}

pub(crate) fn tls_ax_set_native_window_state(
    pid: u32,
    handle: PlatformWindowHandle,
    op: NativeWindowStateOp,
) -> AxCallResult<(bool, bool)> {
    let Ok(wid) = u32::try_from(handle.0) else {
        return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
    };
    with_tls_state(pid, |st| {
        let Some(win) = lookup_or_refresh_window_in_tls(st, wid) else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_set_native_window_state(&win, op)
    })
    .unwrap_or_else(|| AxCallResult::err(AxErrorCode::Failure(-25200), 0))
}

/// `CoreFoundation` `retain` callback for `Arc<WorkerShared>`.
// SAFETY: Invoked by `CoreFoundation` with the raw `Arc<WorkerShared>` pointer supplied at creation;
// body catches all panics so unwinding never crosses FFI (`AGENTS.md §5.1`).
unsafe extern "C-unwind" fn worker_arc_retain_cb(info: *const c_void) -> *const c_void {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !info.is_null() {
            // SAFETY: `info` was created from `Arc::as_ptr(&shared)` for a live `WorkerShared`.
            unsafe {
                Arc::increment_strong_count(info.cast::<WorkerShared>());
            }
        }
    }));
    info
}

/// `CoreFoundation` `release` callback for `Arc<WorkerShared>`.
// SAFETY: Invoked by `CoreFoundation` matching a prior `worker_arc_retain_cb` increment; catches all panics.
unsafe extern "C-unwind" fn worker_arc_release_cb(info: *const c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !info.is_null() {
            // SAFETY: Matches a prior `worker_arc_retain_cb` increment on `Arc<WorkerShared>`.
            unsafe {
                Arc::decrement_strong_count(info.cast::<WorkerShared>());
            }
        }
    }));
}

/// Version-0 `CFRunLoopSource` perform callback executed strictly on the owning PID's worker thread.
// SAFETY: Invoked on this PID's `CFRunLoop` thread while `CFRunLoopSource` retains `WorkerShared`;
// catches all panics so unwinding never crosses FFI (`AGENTS.md §5.1`).
unsafe extern "C-unwind" fn worker_wake_perform_cb(info: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() {
            return;
        }
        // SAFETY: `CFRunLoopSource` holds a retained strong count on `WorkerShared` until dealloc.
        let shared = unsafe { &*info.cast::<WorkerShared>() };
        if shared.stop_requested.load(Ordering::SeqCst) {
            if let Some(rl) = CFRunLoop::current() {
                rl.stop();
            }
            return;
        }

        if shared.init_observer_pending.swap(false, Ordering::SeqCst) {
            let _ = with_tls_state(shared.pid, ensure_app_observer_in_tls);
        }

        let msgs: Vec<WorkerMsg> = shared
            .queue
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default();
        let engine = shared.engine.upgrade();

        for msg in msgs {
            process_worker_msg(shared, msg, engine.as_deref());
        }

        if shared.drain_pending.swap(false, Ordering::SeqCst) {
            if let Some(ref eng) = engine {
                eng.drain_pid_worker(shared.pid);
            }
        }

        if shared.arm_eui_pending.swap(false, Ordering::SeqCst) {
            let _ = with_tls_state(shared.pid, |st| {
                if let Some(ref timer) = st.eui_timer {
                    timer.set_next_fire_date(CFAbsoluteTimeGetCurrent() + EUI_RESTORE_DELAY_SECS);
                }
            });
        }
    }));
}

fn process_worker_msg(
    shared: &WorkerShared,
    msg: WorkerMsg,
    engine: Option<&dyn PidWorkerEngineCallbacks>,
) {
    match msg {
        WorkerMsg::RegisterDeferred(win) => {
            if let Some(eng) = engine {
                verify_and_register_deferred_window(shared, win, eng);
            }
        }
        WorkerMsg::EnumerateApp(meta, source) => {
            if source == AppScan::Launch
                && with_tls_state(shared.pid, |st| st.launch_scan.awaiting_scan()) == Some(true)
            {
                // A duplicate notification cannot extend the activation deadline.
                return;
            }
            enumerate_app_windows_on_worker(shared, &meta, engine, source);
        }
        WorkerMsg::AppActivated(meta) => {
            handle_app_activated_on_worker(shared, &meta, engine);
        }
        WorkerMsg::UpdateAppHidden(is_hidden) => {
            let _ = with_tls_state(shared.pid, |st| {
                st.launch_scan.visibility_changed();
                if let Some(ref mut meta) = st.app_meta {
                    meta.is_hidden = is_hidden;
                }
            });
            if let Some(eng) = engine {
                eng.on_app_hidden_state_changed(shared.pid, is_hidden);
            }
        }
        WorkerMsg::SubscribeWindow(wid) => {
            let _ = with_tls_state(shared.pid, |st| {
                subscribe_window_in_tls(st, wid);
            });
        }
        WorkerMsg::UnsubscribeWindow(wid) => {
            let _ = with_tls_state(shared.pid, |st| {
                unsubscribe_window_in_tls(st, wid);
            });
        }
    }
}

/// Re-verifies a Stage-0 deferred window via live AX before registering on mouse-up so cancelled
/// tab drags never create dead ghost windows (`C5`).
fn verify_and_register_deferred_window(
    shared: &WorkerShared,
    mut pending: PendingMacOsWindow,
    eng: &dyn PidWorkerEngineCallbacks,
) {
    let win = &mut pending.window;
    let wid = win.snapshot.cg_window_id;
    let verified = with_tls_state(shared.pid, |st| {
        let elem = lookup_or_refresh_window_in_tls(st, wid)?;
        if ax_window_id(&elem) != Some(wid) {
            st.windows.remove(&wid);
            return None;
        }
        let Ok(frame) = ax_get_frame(&elem).value else {
            st.windows.remove(&wid);
            return None;
        };
        if pending.created
            && (st.app_meta.as_ref().is_some_and(|meta| meta.is_hidden)
                || ax_copy_bool_attr(&st.app, "AXHidden").value == Ok(true))
        {
            win.app_is_hidden = true;
        }
        let (snapshot, tab_fp) = ax_read_window_snapshot(
            &st.app,
            &elem,
            wid,
            Some(&win.app_id),
            win.snapshot.activation_policy,
        );
        let title = title_from_snapshot(&snapshot);
        if let AxAttr::Present(is_fs) = snapshot.is_fullscreen {
            st.last_fullscreen.insert(wid, is_fs);
        }
        Some((frame, title, snapshot, tab_fp))
    })
    .flatten();

    let Some((frame, title, snapshot, tab_fp)) = verified else {
        let _ = with_tls_state(shared.pid, |st| unsubscribe_window_in_tls(st, wid));
        return;
    };
    win.frame = frame;
    win.title = title;
    win.snapshot = snapshot;
    win.tab_fingerprint = tab_fp;

    pending.created &= shared.frontmost_pid.load(Ordering::Acquire) == shared.pid;
    if eng.register_deferred_window_on_worker_if_alive(pending, &|| {
        !shared.stop_requested.load(Ordering::Acquire)
    }) {
        let _ = with_tls_state(shared.pid, |st| {
            subscribe_window_in_tls(st, wid);
            st.accessory_idle_since = None;
        });
    } else {
        let _ = with_tls_state(shared.pid, |st| unsubscribe_window_in_tls(st, wid));
    }
}

/// Per-PID 100 ms idle `CFRunLoopTimer` callback restoring `AXEnhancedUserInterface` (`H1`, `H3`).
// SAFETY: Invoked on this PID's `CFRunLoop` thread while `CFRunLoopTimer` retains `WorkerShared`;
// catches all panics so unwinding never crosses FFI (`AGENTS.md §5.1`).
unsafe extern "C-unwind" fn worker_eui_timer_cb(_timer: *mut CFRunLoopTimer, info: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() {
            return;
        }
        // SAFETY: `CFRunLoopTimer` holds a retained strong count on `WorkerShared`.
        let shared = unsafe { &*info.cast::<WorkerShared>() };
        if shared.stop_requested.load(Ordering::SeqCst) {
            return;
        }
        if let Some(eng) = shared.engine.upgrade() {
            if let Some(next_delay) = eng.sweep_pid_eui_restore(shared.pid, false) {
                let _ = with_tls_state(shared.pid, |st| {
                    if let Some(ref timer) = st.eui_timer {
                        timer.set_next_fire_date(
                            CFAbsoluteTimeGetCurrent() + next_delay.as_secs_f64(),
                        );
                    }
                });
            }
        }
    }));
}

/// Per-PID maintenance timer retrying failed `AXObserver` registrations (`H4`) and reaping idle
/// `.accessory`/`.prohibited` workers holding zero windows after 30 s (`M9`).
// SAFETY: Invoked on this PID's `CFRunLoop` thread while `CFRunLoopTimer` retains `WorkerShared`;
// catches all panics so unwinding never crosses FFI (`AGENTS.md §5.1`).
unsafe extern "C-unwind" fn worker_maintenance_timer_cb(
    _timer: *mut CFRunLoopTimer,
    info: *mut c_void,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() {
            return;
        }
        // SAFETY: `CFRunLoopTimer` holds a retained strong count on `WorkerShared`.
        let shared = unsafe { &*info.cast::<WorkerShared>() };
        if shared.stop_requested.load(Ordering::SeqCst) {
            return;
        }
        // Return `(rescan_meta, should_reap)` and strictly drop `TLS_AX_STATE` borrow BEFORE
        // calling `enumerate_app_windows_on_worker` so `RefCell::borrow_mut` never re-enters (`H2`)!
        let (rescan_meta, should_reap) = with_tls_state(shared.pid, |st| {
            let was_installed = st.app_observer_installed;
            if !was_installed {
                ensure_app_observer_in_tls(st);
            }
            let pending_wids: Vec<u32> = st.pending_window_subs.keys().copied().collect();
            for wid in pending_wids {
                subscribe_window_in_tls(st, wid);
            }
            let rescan = if (!was_installed && st.app_observer_installed)
                || st.launch_scan.awaiting_scan()
            {
                st.app_meta.clone()
            } else {
                None
            };
            let reap = rescan.is_none()
                && st.accessory_idle_since.is_some_and(|since| {
                    st.windows.is_empty()
                        && since.elapsed().as_secs_f64() >= IDLE_ACCESSORY_REAP_SECS
                });
            (rescan, reap)
        })
        .unwrap_or((None, false));

        if let Some(meta) = rescan_meta {
            let eng = shared.engine.upgrade();
            enumerate_app_windows_on_worker(shared, &meta, eng.as_deref(), AppScan::Retry);
            return;
        }

        if should_reap {
            shared.stop_requested.store(true, Ordering::SeqCst);
            if let Some(workers_arc) = shared.pool_workers.upgrade() {
                if let Ok(mut map) = workers_arc.lock() {
                    if map
                        .get(&shared.pid)
                        .is_some_and(|h| std::ptr::eq(Arc::as_ptr(&h.shared), shared))
                    {
                        map.remove(&shared.pid);
                        if let Some(watcher) = shared.watcher.upgrade() {
                            watcher.unwatch(shared.pid);
                        }
                    }
                }
            }
            if let Some(rl) = CFRunLoop::current() {
                rl.stop();
            }
        }
    }));
}

fn title_from_snapshot(snapshot: &aero_classify::macos::MacosAxSnapshot) -> String {
    match &snapshot.title {
        AxAttr::Present(t) => t.clone(),
        _ => String::new(),
    }
}

fn apply_discovery_outcome(pid: u32, wid: u32, outcome: MacOsDiscoveryOutcome) {
    let _ = with_tls_state(pid, |st| match outcome {
        MacOsDiscoveryOutcome::Registered => {
            subscribe_window_in_tls(st, wid);
            st.accessory_idle_since = None;
        }
        MacOsDiscoveryOutcome::DeferredStage0 => {
            subscribe_destroyed_only_in_tls(st, wid);
            st.accessory_idle_since = None;
        }
        MacOsDiscoveryOutcome::Ignored => {
            st.windows.remove(&wid);
            st.last_fullscreen.remove(&wid);
            maybe_arm_accessory_idle_reap(st);
        }
    });
}

fn enumerate_app_windows_on_worker(
    shared: &WorkerShared,
    meta: &AppMetadata,
    engine: Option<&dyn PidWorkerEngineCallbacks>,
    source: AppScan,
) {
    let (discovered, created) = with_tls_state(shared.pid, |st| {
        st.app_meta = Some(meta.clone());
        let hidden = meta.is_hidden
            || ((source == AppScan::Launch || st.launch_scan.awaiting_scan())
                && ax_copy_bool_attr(&st.app, "AXHidden").value == Ok(true));
        let foreground = shared.frontmost_pid.load(Ordering::Acquire) == shared.pid;
        let created = match st.launch_scan.begin(source, foreground, hidden) {
            Some(created) => created,
            // DidLaunch may precede DidActivate. Never block the worker or leave
            // a background launch eligible for a later Cmd+Tab.
            None if st.maintenance_timer.is_some() => {
                arm_maintenance_timer_in_tls(st, OBS_RETRY_DELAYS_SECS[0]);
                return (Vec::new(), false);
            }
            None => {
                st.launch_scan = LaunchScan::Settled;
                false
            }
        };
        let fresh = ax_copy_windows(&st.app);
        // The foreground PID can be published before its activation message
        // reaches this worker. An empty launch scan must not consume that scan.
        if created
            && source == AppScan::Launch
            && fresh.is_empty()
            && st.maintenance_timer.is_some()
        {
            st.launch_scan = LaunchScan::AwaitingActivation;
            arm_maintenance_timer_in_tls(st, OBS_RETRY_DELAYS_SECS[0]);
        }
        let mut out = Vec::with_capacity(fresh.len());
        for (wid, elem) in fresh {
            if source != AppScan::Inventory
                && engine.is_some_and(|e| e.is_window_tracked(PlatformWindowHandle(u64::from(wid))))
            {
                st.windows.entry(wid).or_insert(elem);
                continue;
            }
            let frame = ax_get_frame(&elem).value.unwrap_or(Rect::new(0, 0, 0, 0));
            let (snapshot, tab_fp) = ax_read_window_snapshot(
                &st.app,
                &elem,
                wid,
                Some(&meta.app_id),
                meta.activation_policy,
            );
            let title = title_from_snapshot(&snapshot);
            if let AxAttr::Present(is_fs) = snapshot.is_fullscreen {
                st.last_fullscreen.insert(wid, is_fs);
            }
            st.windows.insert(wid, elem);
            out.push(DiscoveredMacOsWindow {
                pid: meta.pid,
                app_id: meta.app_id.clone(),
                app_name: meta.app_name.clone(),
                title,
                frame,
                app_is_hidden: hidden,
                snapshot,
                tab_fingerprint: tab_fp,
            });
        }
        maybe_arm_accessory_idle_reap(st);
        (out, created)
    })
    .unwrap_or_default();

    if let Some(eng) = engine {
        for win in discovered {
            if shared.stop_requested.load(Ordering::Acquire) {
                break;
            }
            let wid = win.snapshot.cg_window_id;
            let outcome = eng.on_window_observed_if_alive(
                PendingMacOsWindow {
                    window: win,
                    created: created && shared.frontmost_pid.load(Ordering::Acquire) == shared.pid,
                },
                &|| !shared.stop_requested.load(Ordering::Acquire),
            );
            apply_discovery_outcome(shared.pid, wid, outcome);
        }
    }
}

/// Handles `NSWorkspaceDidActivateApplicationNotification`: discovers only untracked windows and
/// emits `on_native_focus_changed` for the app's `AXFocusedWindow` so `Cmd+Tab` unhides parked
/// windows and cross-app clicks update `global_focus` (`C4`).
fn handle_app_activated_on_worker(
    shared: &WorkerShared,
    meta: &AppMetadata,
    engine: Option<&dyn PidWorkerEngineCallbacks>,
) {
    enumerate_app_windows_on_worker(shared, meta, engine, AppScan::Activation);
    let Some(eng) = engine else {
        return;
    };
    if shared.frontmost_pid.load(Ordering::Acquire) != shared.pid {
        return;
    }
    let focused_wid = with_tls_state(shared.pid, |st| match ax_copy_focused_window_id(&st.app) {
        AxAttr::Present(w) => Some(w),
        _ => None,
    })
    .flatten();
    if let Some(wid) = focused_wid {
        let _ = eng.on_native_focus_changed(
            Some(PlatformWindowHandle(u64::from(wid))),
            is_left_mouse_button_down(),
        );
    }
}

/// `AXObserver` FFI callback executed synchronously on the owning PID's `CFRunLoop` (`H2`, `AGENTS.md §5.1`).
// SAFETY: Invoked synchronously on this PID's `CFRunLoop` thread before observer teardown;
// catches all panics so unwinding never crosses FFI (`AGENTS.md §5.1`).
unsafe extern "C-unwind" fn ax_observer_callback(
    _observer: NonNull<AXObserver>,
    element: NonNull<AXUIElement>,
    notification: NonNull<CFString>,
    refcon: *mut c_void,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if refcon.is_null() {
            return;
        }
        // SAFETY: `refcon` points to the worker's `WorkerShared`, strictly kept alive until after
        // `AXObserver` is unsubscribed and dropped on this exact thread (`H2`).
        let shared = unsafe { &*refcon.cast::<WorkerShared>() };
        if shared.stop_requested.load(Ordering::SeqCst) {
            return;
        }
        let Some(eng) = shared.engine.upgrade() else {
            return;
        };
        // SAFETY: `element` is a valid borrowed `AXUIElement` for the duration of this callback.
        let elem_ref = unsafe { element.as_ref() };
        // SAFETY: `notification` is a valid borrowed `CFString` for the duration of this callback.
        let notif_name = unsafe { notification.as_ref() }.to_string();
        handle_ax_notification(shared, elem_ref, &notif_name, eng.as_ref());
    }));
}

fn handle_ax_notification(
    shared: &WorkerShared,
    elem_ref: &AXUIElement,
    notif_name: &str,
    eng: &dyn PidWorkerEngineCallbacks,
) {
    match notif_name {
        "AXWindowCreated" => handle_ax_window_created(shared, elem_ref, eng),
        "AXUIElementDestroyed" => handle_ax_window_destroyed(shared, elem_ref, eng),
        "AXFocusedWindowChanged" => {
            // Gate on frontmost PID so background apps never hijack active focus (`C4`).
            if shared.frontmost_pid.load(Ordering::Acquire) != shared.pid {
                return;
            }
            let wid = ax_window_id(elem_ref).or_else(|| {
                with_tls_state(shared.pid, |st| match ax_copy_focused_window_id(&st.app) {
                    AxAttr::Present(w) => Some(w),
                    _ => None,
                })
                .flatten()
            });
            if let Some(wid) = wid {
                let _ = eng.on_native_focus_changed(
                    Some(PlatformWindowHandle(u64::from(wid))),
                    is_left_mouse_button_down(),
                );
            }
        }
        "AXMainWindowChanged" => handle_ax_main_window_changed(shared, elem_ref, eng),
        "AXWindowMoved" | "AXWindowResized" => {
            if let Some(wid) = ax_window_id(elem_ref) {
                let handle = PlatformWindowHandle(u64::from(wid));
                if notif_name == "AXWindowResized" {
                    if let Ok(is_fs) = ax_copy_bool_attr(elem_ref, "AXFullScreen").value {
                        let changed = with_tls_state(shared.pid, |st| {
                            let prev = st.last_fullscreen.insert(wid, is_fs);
                            prev != Some(is_fs)
                        })
                        .unwrap_or(false);
                        if changed {
                            eng.on_window_state_changed(handle, Some(is_fs), None);
                        }
                    }
                }
                if let Ok(rect) = ax_get_frame(elem_ref).value {
                    eng.on_window_geometry_observed(handle, rect, is_left_mouse_button_down());
                }
            }
        }
        "AXTitleChanged" => {
            if let Some(wid) = ax_window_id(elem_ref) {
                if let Ok(title) = ax_copy_string_attr(elem_ref, "AXTitle").value {
                    eng.on_window_title_changed(PlatformWindowHandle(u64::from(wid)), title);
                }
            }
        }
        "AXWindowMiniaturized" => {
            if let Some(wid) = ax_window_id(elem_ref) {
                eng.on_window_state_changed(PlatformWindowHandle(u64::from(wid)), None, Some(true));
            }
        }
        "AXWindowDeminiaturized" => {
            if let Some(wid) = ax_window_id(elem_ref) {
                let is_fs = ax_copy_bool_attr(elem_ref, "AXFullScreen").value.ok();
                eng.on_window_state_changed(
                    PlatformWindowHandle(u64::from(wid)),
                    is_fs,
                    Some(false),
                );
            }
        }
        "AXApplicationHidden" => {
            let _ = with_tls_state(shared.pid, |st| {
                st.launch_scan.visibility_changed();
                if let Some(ref mut meta) = st.app_meta {
                    meta.is_hidden = true;
                }
            });
            eng.on_app_hidden_state_changed(shared.pid, true);
        }
        "AXApplicationShown" => {
            let meta_opt = with_tls_state(shared.pid, |st| {
                if let Some(ref mut meta) = st.app_meta {
                    meta.is_hidden = false;
                    return Some(meta.clone());
                }
                None
            })
            .flatten();
            eng.on_app_hidden_state_changed(shared.pid, false);
            if let Some(meta) = meta_opt {
                enumerate_app_windows_on_worker(shared, &meta, Some(eng), AppScan::Unhide);
            }
        }
        _ => {}
    }
}

fn handle_ax_window_created(
    shared: &WorkerShared,
    elem_ref: &AXUIElement,
    eng: &dyn PidWorkerEngineCallbacks,
) {
    let Some(wid) = ax_window_id(elem_ref) else {
        return;
    };
    let discovered = with_tls_state(shared.pid, |st| {
        // The pending scan will read this window with authoritative metadata.
        // Do not consume its first registration with an empty bundle identifier.
        if st.launch_scan.awaiting_scan() {
            return None;
        }
        let meta = st.app_meta.clone()?;
        let frame = ax_get_frame(elem_ref)
            .value
            .unwrap_or(Rect::new(0, 0, 0, 0));
        let (snapshot, tab_fp) = ax_read_window_snapshot(
            &st.app,
            elem_ref,
            wid,
            Some(&meta.app_id),
            meta.activation_policy,
        );
        let title = title_from_snapshot(&snapshot);
        if let AxAttr::Present(is_fs) = snapshot.is_fullscreen {
            st.last_fullscreen.insert(wid, is_fs);
        }
        st.windows.insert(wid, elem_ref.retain());
        Some(DiscoveredMacOsWindow {
            pid: meta.pid,
            app_id: meta.app_id,
            app_name: meta.app_name,
            title,
            frame,
            // NSWorkspace hide notifications may still be queued on the main thread.
            app_is_hidden: meta.is_hidden
                || ax_copy_bool_attr(&st.app, "AXHidden").value == Ok(true),
            snapshot,
            tab_fingerprint: tab_fp,
        })
    })
    .flatten();
    if let Some(win) = discovered {
        let outcome = eng.on_window_observed_if_alive(
            PendingMacOsWindow {
                window: win,
                created: shared.frontmost_pid.load(Ordering::Acquire) == shared.pid,
            },
            &|| !shared.stop_requested.load(Ordering::Acquire),
        );
        apply_discovery_outcome(shared.pid, wid, outcome);
    }
}

fn handle_ax_window_destroyed(
    shared: &WorkerShared,
    elem_ref: &AXUIElement,
    eng: &dyn PidWorkerEngineCallbacks,
) {
    let wid = ax_window_id(elem_ref).or_else(|| {
        with_tls_state(shared.pid, |st| {
            st.windows.iter().find_map(|(&w, cached)| {
                let same = CFEqual(Some(cached.as_ref()), Some(elem_ref.as_ref()));
                same.then_some(w)
            })
        })
        .flatten()
    });
    if let Some(wid) = wid {
        let _ = with_tls_state(shared.pid, |st| {
            unsubscribe_window_in_tls(st, wid);
        });
        eng.on_window_destroyed(shared.pid, PlatformWindowHandle(u64::from(wid)));
    }
}

fn handle_ax_main_window_changed(
    shared: &WorkerShared,
    elem_ref: &AXUIElement,
    eng: &dyn PidWorkerEngineCallbacks,
) {
    let (observed, active_wid) = with_tls_state(shared.pid, |st| {
        let active = ax_window_id(elem_ref);
        if !st.experimental_native_tabs {
            return (None, active);
        }
        let meta_id = st.app_meta.as_ref().map(|m| m.app_id.as_str());
        let policy = st
            .app_meta
            .as_ref()
            .map_or(MacosActivationPolicy::Regular, |m| m.activation_policy);
        let fresh = ax_copy_windows(&st.app);
        let mut list = Vec::with_capacity(fresh.len());
        for (w, elem) in fresh {
            let (snap, tab_fp) = ax_read_window_snapshot(&st.app, &elem, w, meta_id, policy);
            let title = title_from_snapshot(&snap);
            let frame = ax_get_frame(&elem).value.ok();
            // Only cache elements for already-subscribed windows or the candidate `active` window
            // (unsubscribed candidate is pruned immediately if no remap occurred, preventing
            // unbounded unmanaged `AXUIElement` retention and keeping `.accessory` reaping live).
            if st.subscribed_windows.contains(&w) || active == Some(w) {
                st.windows.insert(w, elem);
            }
            if let Some(fp) = tab_fp {
                list.push(ObservedTabWindow {
                    cg_window_id: w,
                    fingerprint: fp,
                    title,
                    frame,
                });
            }
        }
        (Some(list), active)
    })
    .unwrap_or((None, None));
    let remapped = observed
        .as_deref()
        .is_some_and(|obs| eng.on_main_window_changed(shared.pid, obs, active_wid));
    if !remapped {
        if let Some(cand_wid) = active_wid {
            let _ = with_tls_state(shared.pid, |st| {
                if !st.subscribed_windows.contains(&cand_wid) {
                    st.windows.remove(&cand_wid);
                }
            });
        }
    }
    if !remapped && shared.frontmost_pid.load(Ordering::Acquire) == shared.pid {
        if let Some(wid) = active_wid {
            let _ = eng.on_native_focus_changed(
                Some(PlatformWindowHandle(u64::from(wid))),
                is_left_mouse_button_down(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    struct RecordingEngine {
        terminated_tx: mpsc::Sender<u32>,
    }

    impl PidWorkerEngineCallbacks for RecordingEngine {
        fn drain_pid_worker(&self, _pid: u32) {}
        fn sweep_pid_eui_restore(&self, _pid: u32, _force: bool) -> Option<Duration> {
            None
        }
        fn on_window_observed_if_alive(
            &self,
            _win: PendingMacOsWindow,
            _is_alive: &dyn Fn() -> bool,
        ) -> MacOsDiscoveryOutcome {
            MacOsDiscoveryOutcome::Ignored
        }
        fn register_deferred_window_on_worker_if_alive(
            &self,
            _win: PendingMacOsWindow,
            _is_alive: &dyn Fn() -> bool,
        ) -> bool {
            false
        }
        fn on_app_terminated(&self, pid: u32) {
            let _ = self.terminated_tx.send(pid);
        }
        fn is_window_tracked(&self, _handle: PlatformWindowHandle) -> bool {
            false
        }
        fn on_window_destroyed(&self, _pid: u32, _handle: PlatformWindowHandle) {}
        fn on_main_window_changed(
            &self,
            _pid: u32,
            _curr_windows: &[ObservedTabWindow],
            _active_main_wid: Option<u32>,
        ) -> bool {
            false
        }
        fn on_native_focus_changed(
            &self,
            _handle: Option<PlatformWindowHandle>,
            _explicit_user_click: bool,
        ) -> bool {
            false
        }
        fn on_window_geometry_observed(
            &self,
            _handle: PlatformWindowHandle,
            _rect: Rect,
            _left_mouse_down: bool,
        ) {
        }
        fn on_window_title_changed(&self, _handle: PlatformWindowHandle, _title: String) {}
        fn on_window_state_changed(
            &self,
            _handle: PlatformWindowHandle,
            _is_native_fullscreen: Option<bool>,
            _is_minimized: Option<bool>,
        ) {
        }
        fn on_app_hidden_state_changed(&self, _pid: u32, _is_app_hidden: bool) {}
    }

    #[test]
    fn pid_worker_pool_notifies_engine_when_non_launchservices_process_exits_and_on_esrch()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, rx) = mpsc::channel::<u32>();
        let engine = Arc::new(RecordingEngine { terminated_tx: tx });
        let engine_trait: Arc<dyn PidWorkerEngineCallbacks> = engine;
        let pool = PidWorkerPool::new(false, Arc::new(AtomicU32::new(0)));
        pool.attach_engine(Arc::downgrade(&engine_trait));

        // 1. Live non-LaunchServices process exits via SIGKILL (no NSWorkspace notification).
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let pid = child.id();

        assert!(pool.schedule_drain(pid), "live PID must spawn worker");

        // 1b. A stale `worker_gen` kernel exit event MUST NOT stop the active worker or notify engine.
        let active_gen = pool
            .workers
            .lock()
            .ok()
            .and_then(|m| m.get(&pid).map(|h| h.shared.worker_gen))
            .ok_or("active worker missing")?;
        handle_kernel_pid_exit(
            &Arc::downgrade(&pool.workers),
            &pool.engine,
            pid,
            active_gen.wrapping_add(999),
        );
        assert!(
            pool.workers.lock().is_ok_and(|m| m.contains_key(&pid)),
            "stale worker_gen must not remove active worker"
        );
        assert!(
            rx.try_recv().is_err(),
            "stale worker_gen must not invoke on_app_terminated"
        );

        child.kill()?;
        let _ = child.wait();

        let terminated_pid = rx.recv_timeout(Duration::from_secs(2))?;
        assert_eq!(terminated_pid, pid);

        // 2. Spawning a worker for an already-dead PID hits ESRCH, cleans up, and notifies engine.
        assert!(
            !pool.schedule_drain(pid),
            "already-dead PID must not remain registered in PidWorkerPool"
        );
        let esrch_pid = rx.recv_timeout(Duration::from_secs(1))?;
        assert_eq!(esrch_pid, pid);
        assert!(
            pool.workers.lock().is_ok_and(|m| !m.contains_key(&pid)),
            "dead PID must not remain in PidWorkerPool.workers"
        );

        assert!(pool.shutdown_all(Duration::from_secs(2)));
        Ok(())
    }
}
