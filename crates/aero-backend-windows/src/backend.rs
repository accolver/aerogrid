//! `WindowsBackend` implementing `aero_platform::PlatformBackend` (`TDD.md §9`).
//!
//! Spawns:
//! - **Thread 2**: hidden top-level `WS_OVERLAPPEDWINDOW` (NEVER `HWND_MESSAGE`, never shown)
//!   pumping broadcast/session messages (`WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`, `WM_DPICHANGED`,
//!   `WM_POWERBROADCAST`, `WM_WTSSESSION_CHANGE`, `TaskbarCreated`, `WM_CLOSE`, `WM_ENDSESSION`)
//!   and owning the 6 narrow `SetWinEventHook` ranges + `EVENT_SYSTEM_DESKTOPSWITCH`.
//! - **Thread 1 + Thread 1b**: via [`KeyboardHookHandle`].
//!
//! Hard bans respected:
//! - Zero `BeginDeferWindowPos`, `SWP_NOSENDCHANGING`, `HWND_MESSAGE`,
//!   `SetWindowCompositionAttribute`, `CreateProcessWithTokenW`, or `CreateProcessAsUserW`.
//! - Zero undocumented COM vtable dispatch in `dispatch_hide_and_focus`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aero_classify::WindowDecision;
use aero_classify::win32::{Win32Classification, classify_win32_window_full};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, MonitorInfo,
    NativeWindowStateOp, PlatformBackend, PlatformError, PlatformEvent, PlatformWindowHandle,
    Point, RecoveryEntry, Rect, RestoreSummary, RpcPayload, RuntimeBackendConfig, SimInstant,
    TrayMenuState, VolumeOp, WindowCreationInfo, WindowHideOp, WindowShowMoveOp,
};
use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC};
use windows_sys::core::BOOL;

#[link(name = "kernel32")]
// SAFETY: Matches the exact Windows `kernel32.dll` `GetModuleHandleW` ABI signature.
unsafe extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut core::ffi::c_void;
}

/// Local `SHELLEXECUTEINFOW` layout (mirrors `win32_util.rs` without adding `Win32_System_Registry`).
#[repr(C)]
#[allow(non_snake_case)]
struct ShellExecuteInfoW {
    cbSize: u32,
    fMask: u32,
    hwnd: HWND,
    lpVerb: *const u16,
    lpFile: *const u16,
    lpParameters: *const u16,
    lpDirectory: *const u16,
    nShow: i32,
    hInstApp: *mut core::ffi::c_void,
    lpIDList: *mut core::ffi::c_void,
    lpClass: *const u16,
    hkeyClass: *mut core::ffi::c_void,
    dwHotKey: u32,
    hIconOrMonitor: *mut core::ffi::c_void,
    hProcess: HANDLE,
}

#[link(name = "shell32")]
// SAFETY: Matches the exact Windows `shell32.dll` `ShellExecuteExW` ABI signature with `ShellExecuteInfoW`.
unsafe extern "system" {
    fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> BOOL;
}
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, GA_ROOTOWNER,
    GetAncestor, GetMessageW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    IsZoomed, KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SW_MINIMIZE, SW_SHOWNORMAL, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOCOPYBITS, SWP_NOZORDER, SWP_SHOWWINDOW, SetTimer, SetWindowPos, ShowWindowAsync,
    TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_LBUTTONUP,
    WM_POWERBROADCAST, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};

use crate::geometry::{CrossDpiAction, CrossDpiMoveState, ShadowInsets};
use crate::hook::KeyboardHookHandle;
use crate::keymap::{DEFAULT_MASK_KEY_VK, ModeKeymap, compile_mode_keymap, generate_input_tag};
use crate::shell::{
    CloakBuildStatus, ComShellClientsState, WindowsBuildVersion, check_cloak_build_support,
};
use crate::tray::WindowsTray;
use crate::win32_util::{
    EnumeratedWin32Window, FullscreenSavedState, compute_window_shadow_insets_opt,
    enumerate_monitors, enumerate_top_level_windows, expand_rect_for_shadow,
    format_window_debug_info, get_cursor_position, hide_window_minimized, hit_test_window_at,
    now_sim, os_str_to_wide_null, query_process_start_time, read_foreign_window_title,
    set_cursor_position, set_dwm_transitions_disabled, set_window_borderless_fullscreen,
    snapshot_window, to_wide_null, unhide_and_clear_zoom, unlock_and_focus_window,
    visible_window_rect,
};

/// Custom window message dispatching off-Brain full refresh onto Thread 2.
const WM_APP_FULL_REFRESH: u32 = WM_APP + 1;
/// Custom window message applying coalesced [`TrayMenuState`] updates on Thread 2.
const WM_APP_TRAY_UPDATE: u32 = WM_APP + 2;
/// Custom window message receiving `Shell_NotifyIconW` mouse/context-menu callbacks on Thread 2.
const WM_APP_TRAY_CALLBACK: u32 = WM_APP + 3;
/// Custom window message toggling the 50 ms Focus-Follows-Mouse `WM_TIMER` poller on Thread 2.
const WM_APP_SET_FFM: u32 = WM_APP + 4;
/// Timer identifier for the Focus-Follows-Mouse cursor poller on Thread 2.
const FFM_TIMER_ID: usize = 0xAE01;
/// Focus-Follows-Mouse polling cadence in milliseconds.
const FFM_POLL_INTERVAL_MS: u32 = 50;
/// Grace window after `dispatch_hide_and_focus` hides a window during which an
/// asynchronous `EVENT_SYSTEM_FOREGROUND` bounce on that window is treated as a
/// hide-transition echo rather than an explicit user Alt+Tab activation.
const SELF_HIDE_BOUNCE_GRACE_US: u64 = 250_000;

/// `ENDSESSION_CLOSEAPP` flag from `winuser.h`.
const ENDSESSION_CLOSEAPP: usize = 0x0000_0001;

/// Narrow `SetWinEventHook` ranges (`TDD.md §9.1`).
const WIN_EVENT_RANGES: [(u32, u32); 9] = [
    (0x0003, 0x0003), // EVENT_SYSTEM_FOREGROUND
    (0x000A, 0x000B), // EVENT_SYSTEM_MOVESIZESTART..=EVENT_SYSTEM_MOVESIZEEND
    (0x0010, 0x0017), // EVENT_SYSTEM_MINIMIZESTART..=EVENT_SYSTEM_MINIMIZEEND + dialogs
    (0x0020, 0x0020), // EVENT_SYSTEM_DESKTOPSWITCH
    (0x8000, 0x8001), // EVENT_OBJECT_CREATE..=EVENT_OBJECT_DESTROY
    (0x8002, 0x8003), // EVENT_OBJECT_SHOW..=EVENT_OBJECT_HIDE
    (0x800B, 0x800B), // EVENT_OBJECT_LOCATIONCHANGE
    (0x800C, 0x800C), // EVENT_OBJECT_NAMECHANGE
    (0x8017, 0x8018), // EVENT_OBJECT_CLOAKED..=EVENT_OBJECT_UNCLOAKED
];

const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const EVENT_SYSTEM_MOVESIZESTART: u32 = 0x000A;
const EVENT_SYSTEM_MOVESIZEEND: u32 = 0x000B;
const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x0016;
const EVENT_SYSTEM_MINIMIZEEND: u32 = 0x0017;
const EVENT_SYSTEM_DESKTOPSWITCH: u32 = 0x0020;
const EVENT_OBJECT_CREATE: u32 = 0x8000;
const EVENT_OBJECT_DESTROY: u32 = 0x8001;
const EVENT_OBJECT_SHOW: u32 = 0x8002;
const EVENT_OBJECT_HIDE: u32 = 0x8003;
const EVENT_OBJECT_LOCATIONCHANGE: u32 = 0x800B;
const EVENT_OBJECT_NAMECHANGE: u32 = 0x800C;
const EVENT_OBJECT_UNCLOAKED: u32 = 0x8018;

const WTS_SESSION_LOCK: usize = 0x7;
const WTS_SESSION_UNLOCK: usize = 0x8;
const WTS_REMOTE_CONNECT: usize = 0x3;

const DWM_CLOAKED_APP: u32 = 0x1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingCreateEntry {
    owner: (u32, u64),
    saw_app_cloak_or_show: bool,
}

/// CREATE often precedes visibility (or arrives while an app is `DWM_CLOAKED_APP` /
/// `ShowWindow(SW_HIDE)` during Electron/WinUI 3 initialization). Only the first
/// matching manageable SHOW/foreground (or UNCLOAKED after app-cloaked CREATE/SHOW)
/// can complete a launch; activation, tray restore, and virtual-desktop uncloak alone
/// are not evidence.
#[derive(Default)]
struct PendingCreates(HashMap<u64, PendingCreateEntry>);

impl PendingCreates {
    #[cfg(test)]
    fn observe(
        &mut self,
        event: u32,
        handle: u64,
        owner: (u32, u64),
        waiting_for_show: bool,
    ) -> bool {
        self.observe_with_cloak(event, handle, owner, waiting_for_show, false)
    }

    fn observe_with_cloak(
        &mut self,
        event: u32,
        handle: u64,
        owner: (u32, u64),
        waiting_for_show: bool,
        app_cloaked: bool,
    ) -> bool {
        match event {
            EVENT_OBJECT_CREATE if waiting_for_show => {
                self.0.remove(&handle);
                // Bound memory even if an application leaks invisible HWNDs.
                if owner.0 != 0 && self.0.len() < 4096 {
                    self.0.insert(
                        handle,
                        PendingCreateEntry {
                            owner,
                            saw_app_cloak_or_show: app_cloaked,
                        },
                    );
                }
                false
            }
            EVENT_OBJECT_CREATE => {
                self.0.remove(&handle);
                true
            }
            EVENT_OBJECT_SHOW | EVENT_SYSTEM_FOREGROUND => {
                if waiting_for_show {
                    match self.0.get_mut(&handle) {
                        Some(entry) if entry.owner == owner => {
                            entry.saw_app_cloak_or_show = true;
                        }
                        Some(_) => {
                            self.0.remove(&handle);
                        }
                        None => {}
                    }
                    return false;
                }
                self.0
                    .remove(&handle)
                    .is_some_and(|entry| entry.owner == owner)
            }
            EVENT_OBJECT_UNCLOAKED => {
                if waiting_for_show {
                    if self
                        .0
                        .get(&handle)
                        .is_some_and(|entry| entry.owner != owner)
                    {
                        self.0.remove(&handle);
                    }
                    return false;
                }
                self.0
                    .remove(&handle)
                    .is_some_and(|entry| entry.owner == owner && entry.saw_app_cloak_or_show)
            }
            _ => {
                self.0.remove(&handle);
                false
            }
        }
    }
}

/// Per-thread state exclusively accessed by Thread 2 (`wnd_proc` and `win_event_proc`).
struct MessagePumpState {
    event_tx: SyncSender<PlatformEvent>,
    taskbar_created_msg: u32,
    shutdown_flag: Arc<AtomicBool>,
    topology_epoch: Arc<AtomicU64>,
    hook: Weak<KeyboardHookHandle>,
    self_hidden: Arc<Mutex<HashMap<u64, SimInstant>>>,
    shadow_cache: Arc<Mutex<HashMap<u64, ShadowInsets>>>,
    fullscreen_saved: Arc<Mutex<HashMap<u64, FullscreenSavedState>>>,
    pending_tray_state: Arc<Mutex<TrayMenuState>>,
    tray: WindowsTray,
    known_managed: HashSet<u64>,
    pending_creates: PendingCreates,
    clock_origin: Instant,
    wts_registered: bool,
    ffm_enabled: bool,
    last_ffm_point: Option<Point>,
}

thread_local! {
    static PUMP_STATE: Cell<*mut MessagePumpState> = const { Cell::new(ptr::null_mut()) };
}

struct PumpStateGuard;

impl PumpStateGuard {
    fn install(state: &mut MessagePumpState) -> Self {
        PUMP_STATE.with(|cell| cell.set(ptr::from_mut(state)));
        Self
    }
}

impl Drop for PumpStateGuard {
    fn drop(&mut self) {
        PUMP_STATE.with(|cell| cell.set(ptr::null_mut()));
    }
}

/// Native Windows implementation of [`PlatformBackend`] (`TDD.md §9`).
pub struct WindowsBackend {
    hwnd: isize,
    msg_thread: Option<JoinHandle<()>>,
    hook: Option<Arc<KeyboardHookHandle>>,
    shutdown_requested: Arc<AtomicBool>,
    shutdown_cv: Arc<(Mutex<bool>, Condvar)>,
    dpi_workers: Arc<(Mutex<usize>, Condvar)>,
    topology_epoch: Arc<AtomicU64>,
    self_hidden: Arc<Mutex<HashMap<u64, SimInstant>>>,
    shadow_cache: Arc<Mutex<HashMap<u64, ShadowInsets>>>,
    fullscreen_saved: Arc<Mutex<HashMap<u64, FullscreenSavedState>>>,
    pending_tray_state: Arc<Mutex<TrayMenuState>>,
    input_tag: usize,
    event_tx: SyncSender<PlatformEvent>,
    clock_origin: Instant,
    cloak_build_status: CloakBuildStatus,
    com_state: ComShellClientsState,
    watchdog_active: bool,
}

// SAFETY: `WindowsBackend` stores an immutable `HWND` integer (used only with thread-safe Win32 calls), `Arc`-wrapped atomics, a `SyncSender`, and `JoinHandle`s.
unsafe impl Send for WindowsBackend {}
// SAFETY: `&WindowsBackend` never mutates non-atomic internal state.
unsafe impl Sync for WindowsBackend {}

impl std::fmt::Debug for WindowsBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowsBackend")
            .field("hwnd", &self.hwnd)
            .field("cloak_build_status", &self.cloak_build_status)
            .field("watchdog_active", &self.watchdog_active)
            .finish_non_exhaustive()
    }
}

impl WindowsBackend {
    /// Starts [`WindowsBackend`] with an empty initial keymap, conservative unverified build
    /// status, and no active watchdog.
    pub fn new(event_tx: SyncSender<PlatformEvent>) -> Result<Self, String> {
        Self::start(
            event_tx,
            Arc::new(ModeKeymap::new()),
            WindowsBuildVersion {
                major: 0,
                minor: 0,
                build: 0,
            },
            false,
        )
    }

    /// Starts the hidden message-pump thread (Thread 2) with `WinEvent` hooks and the
    /// dedicated `WH_KEYBOARD_LL` hook + mask-key injector threads (Thread 1 / 1b),
    /// using `Instant::now()` as the monotonic clock origin.
    pub fn start(
        event_tx: SyncSender<PlatformEvent>,
        initial_keymap: Arc<ModeKeymap>,
        build_version: WindowsBuildVersion,
        watchdog_active: bool,
    ) -> Result<Self, String> {
        Self::start_with_clock_origin(
            event_tx,
            initial_keymap,
            build_version,
            watchdog_active,
            Instant::now(),
        )
    }

    /// Starts the hidden message-pump thread (Thread 2) with `WinEvent` hooks and the
    /// dedicated `WH_KEYBOARD_LL` hook + mask-key injector threads (Thread 1 / 1b)
    /// using an explicit monotonic `clock_origin` for emitted [`PlatformEvent`] timestamps.
    pub fn start_with_clock_origin(
        event_tx: SyncSender<PlatformEvent>,
        initial_keymap: Arc<ModeKeymap>,
        build_version: WindowsBuildVersion,
        watchdog_active: bool,
        clock_origin: Instant,
    ) -> Result<Self, String> {
        let cloak_build_status = check_cloak_build_support(build_version);
        let com_state = ComShellClientsState::default();
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let shutdown_cv = Arc::new((Mutex::new(false), Condvar::new()));
        let dpi_workers = Arc::new((Mutex::new(0usize), Condvar::new()));
        let topology_epoch = Arc::new(AtomicU64::new(1));
        let self_hidden = Arc::new(Mutex::new(HashMap::new()));
        let shadow_cache = Arc::new(Mutex::new(HashMap::new()));
        let fullscreen_saved = Arc::new(Mutex::new(HashMap::new()));
        let pending_tray_state = Arc::new(Mutex::new(initial_tray_state()));
        let input_tag = generate_input_tag().unwrap_or(1);

        let hook = Arc::new(KeyboardHookHandle::spawn_with_clock_origin(
            initial_keymap,
            event_tx.clone(),
            DEFAULT_MASK_KEY_VK,
            clock_origin,
        )?);

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let tx_for_pump = event_tx.clone();
        let shutdown_for_pump = Arc::clone(&shutdown_requested);
        let epoch_for_pump = Arc::clone(&topology_epoch);
        let hook_for_pump = Arc::downgrade(&hook);
        let self_hidden_for_pump = Arc::clone(&self_hidden);
        let shadow_cache_for_pump = Arc::clone(&shadow_cache);
        let fullscreen_saved_for_pump = Arc::clone(&fullscreen_saved);
        let tray_state_for_pump = Arc::clone(&pending_tray_state);

        let msg_thread = thread::Builder::new()
            .name("aero-win32-pump".to_owned())
            .spawn(move || {
                run_message_pump_thread(
                    tx_for_pump,
                    shutdown_for_pump,
                    epoch_for_pump,
                    hook_for_pump,
                    self_hidden_for_pump,
                    shadow_cache_for_pump,
                    fullscreen_saved_for_pump,
                    tray_state_for_pump,
                    clock_origin,
                    &ready_tx,
                );
            })
            .map_err(|e| format!("failed to spawn Win32 message pump thread: {e}"))?;

        let hwnd = match ready_rx.recv() {
            Ok(Ok(h)) => h,
            Ok(Err(err)) => {
                let _ = msg_thread.join();
                return Err(err);
            }
            Err(_) => {
                let _ = msg_thread.join();
                return Err(
                    "Win32 message pump thread exited before signaling readiness".to_owned(),
                );
            }
        };

        Ok(Self {
            hwnd,
            msg_thread: Some(msg_thread),
            hook: Some(hook),
            shutdown_requested,
            shutdown_cv,
            dpi_workers,
            topology_epoch,
            self_hidden,
            shadow_cache,
            fullscreen_saved,
            pending_tray_state,
            input_tag,
            event_tx,
            clock_origin,
            cloak_build_status,
            com_state,
            watchdog_active,
        })
    }

    /// Returns `true` if `WM_CLOSE` or OS shutdown has requested daemon termination.
    pub fn shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::Acquire)
    }

    /// Exposes the current handle to the keyboard hook threads for keymap/mask updates.
    pub fn keyboard_hook(&self) -> Option<&KeyboardHookHandle> {
        self.hook.as_deref()
    }

    fn evict_handle_caches(&self, raw_handle: u64) {
        if let Ok(mut hidden) = self.self_hidden.lock() {
            hidden.remove(&raw_handle);
        }
        if let Ok(mut cache) = self.shadow_cache.lock() {
            cache.remove(&raw_handle);
        }
        if let Ok(mut saved) = self.fullscreen_saved.lock() {
            saved.remove(&raw_handle);
        }
    }

    fn wait_dpi_workers_idle(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        if let Ok(mut guard) = self.dpi_workers.0.lock() {
            while *guard > 0 {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let Ok((next, _)) = self.dpi_workers.1.wait_timeout(guard, deadline - now) else {
                    break;
                };
                guard = next;
            }
        }
    }

    fn spawn_cross_dpi_settle_worker(
        &self,
        op: WindowShowMoveOp,
        plan_id: u64,
        monitors: &[MonitorInfo],
    ) {
        let target_dpi = target_dpi_for_rect(op.target_rect, monitors);
        let started_at_us = now_sim(self.clock_origin).0;
        let fallback_handle = op.handle;
        let fallback_tx_gen = op.tx_gen;
        let fallback_rect = op.target_rect;
        let hwnd = op.handle.0 as HWND;
        let mut pid: u32 = 0;
        // SAFETY: Thread-safe kernel metadata lookup borrowing `hwnd`; `pid` is a valid stack `u32`.
        let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        let process_start_time = query_process_start_time(pid).unwrap_or(0);
        let dpi_workers = Arc::clone(&self.dpi_workers);
        if let Ok(mut count) = dpi_workers.0.lock() {
            *count = count.saturating_add(1);
        }
        let ctx = CrossDpiSettleCtx {
            op,
            plan_id,
            pid,
            process_start_time,
            target_dpi,
            started_at_us,
            event_tx: self.event_tx.clone(),
            topology_epoch: Arc::clone(&self.topology_epoch),
            shutdown_requested: Arc::clone(&self.shutdown_requested),
            shutdown_cv: Arc::clone(&self.shutdown_cv),
            self_hidden: Arc::clone(&self.self_hidden),
            shadow_cache: Arc::clone(&self.shadow_cache),
            fullscreen_saved: Arc::clone(&self.fullscreen_saved),
            clock_origin: self.clock_origin,
        };

        let worker_counter = Arc::clone(&dpi_workers);
        if thread::Builder::new()
            .name("aero-win-dpi".to_owned())
            .spawn(move || {
                struct DpiWorkerGuard(Arc<(Mutex<usize>, Condvar)>);
                impl Drop for DpiWorkerGuard {
                    fn drop(&mut self) {
                        if let Ok(mut count) = self.0.0.lock() {
                            *count = count.saturating_sub(1);
                            if *count == 0 {
                                self.0.1.notify_all();
                            }
                        }
                    }
                }
                let _guard = DpiWorkerGuard(worker_counter);
                run_cross_dpi_settle_worker(&ctx);
            })
            .is_err()
        {
            if let Ok(mut count) = dpi_workers.0.lock() {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    dpi_workers.1.notify_all();
                }
            }
            let _ = self.event_tx.try_send(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Applied {
                    handle: fallback_handle,
                    tx_gen: fallback_tx_gen,
                    observed_rect: fallback_rect,
                },
                at: now_sim(self.clock_origin),
            });
        }
    }

    fn resolve_shadow_insets(&self, raw_handle: u64, hwnd: HWND) -> ShadowInsets {
        match compute_window_shadow_insets_opt(hwnd) {
            Some(measured) => {
                if let Ok(mut cache) = self.shadow_cache.lock() {
                    cache.insert(raw_handle, measured);
                }
                measured
            }
            None => self
                .shadow_cache
                .lock()
                .ok()
                .and_then(|cache| cache.get(&raw_handle).copied())
                .unwrap_or_default(),
        }
    }
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        self.shutdown_requested.store(true, Ordering::Release);
        if let Ok(mut stopping) = self.shutdown_cv.0.lock() {
            *stopping = true;
            self.shutdown_cv.1.notify_all();
        }

        // Shut down hook threads first so no further keyboard events fire during teardown.
        let _ = self.hook.take();

        if self.hwnd != 0 {
            let hwnd = self.hwnd as HWND;
            // SAFETY: `PostMessageW` is thread-safe and delivers `WM_CLOSE` asynchronously to Thread 2, which destroys the window and unhooks all `SetWinEventHook` handles before exiting.
            unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            self.hwnd = 0;
        }

        if let Some(handle) = self.msg_thread.take() {
            let _ = handle.join();
        }
        self.wait_dpi_workers_idle(Duration::from_millis(500));
    }
}

impl PlatformBackend for WindowsBackend {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::MODAL_SINGLE_KEYS
            | BackendCapabilities::DYNAMIC_HOTKEY_RELOAD
            | BackendCapabilities::POINTER_WARP
            | BackendCapabilities::POINTER_QUERY
            | BackendCapabilities::FOCUS_FOLLOWS_MOUSE
            | BackendCapabilities::NATIVE_MINIMIZE
            | BackendCapabilities::WORKSPACE_CLEAN_UNMAP
            | BackendCapabilities::VOLUME_CONTROL
            | BackendCapabilities::TRAY_ICON
    }

    fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<WindowShowMoveOp>) {
        // Per-window `SetWindowPos` only — NEVER `BeginDeferWindowPos`, NEVER `SWP_NOSENDCHANGING`.
        let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS | SWP_ASYNCWINDOWPOS;
        let has_cross_dpi = ops.iter().any(|op| op.cross_dpi_move);
        let monitors = if has_cross_dpi {
            enumerate_monitors()
        } else {
            Vec::new()
        };

        for op in ops {
            let hwnd = op.handle.0 as HWND;
            // SAFETY: Read-only kernel check verifying `hwnd` is still a valid window handle.
            let alive = !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 };
            if !alive {
                self.evict_handle_caches(op.handle.0);
                let _ = self.event_tx.try_send(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::WindowGone {
                        handle: op.handle,
                        tx_gen: op.tx_gen,
                    },
                    at: now_sim(self.clock_origin),
                });
                continue;
            }

            let mut op_flags = flags;
            if op.unhide {
                if let Ok(mut hidden) = self.self_hidden.lock() {
                    hidden.remove(&op.handle.0);
                }
                set_dwm_transitions_disabled(hwnd, true);
                // SAFETY: Read-only kernel checks for iconic/zoomed state.
                let needs_restore = unsafe { IsIconic(hwnd) != 0 || IsZoomed(hwnd) != 0 };
                if needs_restore {
                    unhide_and_clear_zoom(hwnd);
                } else {
                    // Combine move + reveal into one atomic `SetWindowPos` call with zero DWM transition.
                    op_flags |= SWP_SHOWWINDOW;
                }
            } else {
                // SAFETY: Read-only kernel check for maximized state so snapped/zoomed windows can tile.
                if unsafe { IsZoomed(hwnd) != 0 } {
                    set_dwm_transitions_disabled(hwnd, true);
                    unhide_and_clear_zoom(hwnd);
                }
            }

            let insets = self.resolve_shadow_insets(op.handle.0, hwnd);
            let outer = expand_rect_for_shadow(op.target_rect, insets);

            // Pass 1 (or single-pass move for same-DPI monitors).
            // SAFETY: `SetWindowPos` with `SWP_ASYNCWINDOWPOS` is safe from any thread, never blocks on hung queues, validates foreign `hwnd` internally, and returns 0 on destroyed handles.
            let swp_ok = unsafe {
                SetWindowPos(
                    hwnd,
                    ptr::null_mut(),
                    outer.x,
                    outer.y,
                    outer.width,
                    outer.height,
                    op_flags,
                )
            };

            // SAFETY: Read-only kernel check to distinguish destroyed window from transient `SetWindowPos` failure.
            if swp_ok == 0 && unsafe { IsWindow(hwnd) == 0 } {
                self.evict_handle_caches(op.handle.0);
                let _ = self.event_tx.try_send(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::WindowGone {
                        handle: op.handle,
                        tx_gen: op.tx_gen,
                    },
                    at: now_sim(self.clock_origin),
                });
                continue;
            }

            if op.cross_dpi_move {
                self.spawn_cross_dpi_settle_worker(op, plan_id, &monitors);
                continue;
            }

            let _ = self.event_tx.try_send(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Applied {
                    handle: op.handle,
                    tx_gen: op.tx_gen,
                    observed_rect: op.target_rect,
                },
                at: now_sim(self.clock_origin),
            });
        }
    }

    fn dispatch_hide_and_focus(
        &self,
        _plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    ) {
        let _ = (
            &self.cloak_build_status,
            &self.com_state,
            self.watchdog_active,
        );

        let hidden_at = now_sim(self.clock_origin);
        let mut live_hides = Vec::with_capacity(hides.len());

        for hide_op in hides {
            let hwnd = hide_op.handle.0 as HWND;
            // SAFETY: Read-only kernel check verifying `hwnd` is still a valid window handle.
            if hwnd.is_null() || unsafe { IsWindow(hwnd) == 0 } {
                self.evict_handle_caches(hide_op.handle.0);
                let _ = self.event_tx.try_send(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::WindowGone {
                        handle: hide_op.handle,
                        tx_gen: hide_op.tx_gen,
                    },
                    at: now_sim(self.clock_origin),
                });
                continue;
            }
            live_hides.push(hide_op);
        }

        // Pre-register every outgoing window in `self_hidden` BEFORE minimizing any of them so
        // an async Z-order focus bounce onto a sibling window cannot look like a user Alt+Tab.
        if !live_hides.is_empty()
            && let Ok(mut hidden) = self.self_hidden.lock()
        {
            for hide_op in &live_hides {
                hidden.insert(hide_op.handle.0, hidden_at);
            }
        }

        // Move foreground focus off the outgoing workspace FIRST (to either the incoming window
        // or the desktop shell window when switching to an empty workspace) so minimizing the
        // outgoing windows never causes Windows to auto-activate a sibling outgoing window.
        if let Some(focus_op) = focus.as_ref() {
            let hwnd = focus_op.target.map_or(ptr::null_mut(), |h| h.0 as HWND);
            let _ = unlock_and_focus_window(hwnd, self.input_tag);
        }

        for hide_op in live_hides {
            let hwnd = hide_op.handle.0 as HWND;
            let stamped = now_sim(self.clock_origin);
            if let Ok(mut hidden) = self.self_hidden.lock() {
                hidden.insert(hide_op.handle.0, stamped);
            }
            let _ = hide_window_minimized(hwnd);
            let _ = self.event_tx.try_send(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Hidden {
                    handle: hide_op.handle,
                    tx_gen: hide_op.tx_gen,
                },
                at: stamped,
            });
        }

        if let Some(focus_op) = focus {
            let _ = self.event_tx.try_send(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied {
                    focus_gen: focus_op.focus_gen,
                    target: focus_op.target,
                },
                at: now_sim(self.clock_origin),
            });
        }
    }

    fn dispatch_warp_pointer(&self, _plan_id: u64, point: Point) {
        let _ = set_cursor_position(point);
    }

    fn set_active_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
    ) {
        let compiled = compile_mode_keymap(&keymap);
        if let Some(hook) = self.hook.as_deref() {
            hook.set_keymap(Arc::new(compiled));
        }
        let _ = self.event_tx.try_send(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::BindingsApplied {
                mode: mode.to_owned(),
                warnings: Vec::new(),
            }),
            at: now_sim(self.clock_origin),
        });
    }

    fn request_full_refresh(&self, epoch: u64) {
        self.topology_epoch.store(epoch, Ordering::Release);
        if self.hwnd != 0 {
            let hwnd = self.hwnd as HWND;
            let w_param = usize::try_from(epoch).unwrap_or(usize::MAX);
            // SAFETY: Thread-safe asynchronous `PostMessageW` to Thread 2's hidden window so full enumeration never blocks the Brain thread.
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_FULL_REFRESH, w_param, 0);
            }
        }
    }

    fn close_window_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        quit_if_last: bool,
    ) {
        let hwnd = handle.0 as HWND;
        // SAFETY: Read-only kernel check verifying `hwnd` is still a valid window handle.
        let closed = if hwnd.is_null() || unsafe { IsWindow(hwnd) == 0 } {
            false
        } else if quit_if_last {
            let mut pid: u32 = 0;
            // SAFETY: Thread-safe kernel metadata lookup borrowing `hwnd`; `pid` is a valid stack `u32`.
            let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
            // SAFETY: Asynchronous `WM_CLOSE` post to target window; never blocks on hung apps and never sends `WM_QUIT`/`TerminateProcess` cross-process so unsaved-data dialogs remain intact.
            let target_posted = unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0 };
            if pid != 0 && count_visible_top_level_windows_for_pid(pid) <= 1 {
                // SAFETY: Read-only ancestor lookup returning the owned root window (or null).
                let root_owner = unsafe { GetAncestor(hwnd, GA_ROOTOWNER) };
                if !root_owner.is_null() && root_owner != hwnd {
                    let mut owner_pid: u32 = 0;
                    // SAFETY: Thread-safe kernel metadata lookup verifying `root_owner` belongs to the same PID before posting `WM_CLOSE`.
                    let _ = unsafe { GetWindowThreadProcessId(root_owner, &raw mut owner_pid) };
                    if owner_pid == pid
                        // SAFETY: Read-only kernel check verifying `root_owner` is live before posting `WM_CLOSE`.
                        && unsafe { IsWindow(root_owner) != 0 }
                    {
                        // SAFETY: Asynchronous `WM_CLOSE` post to the last visible window's same-PID root owner.
                        unsafe {
                            let _ = PostMessageW(root_owner, WM_CLOSE, 0, 0);
                        }
                    }
                }
            }
            target_posted
        } else {
            // SAFETY: Asynchronous `WM_CLOSE` post to target window; never blocks on hung apps.
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0 }
        };
        let _ = self.event_tx.try_send(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::CloseDispatched { closed }),
            at: now_sim(self.clock_origin),
        });
    }

    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>) {
        let titles = handles
            .into_iter()
            .map(|h| (h, read_foreign_window_title(h.0 as HWND)))
            .collect();
        let _ = self.event_tx.try_send(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::WindowTitles(titles)),
            at: now_sim(self.clock_origin),
        });
    }

    fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle) {
        let raw_hwnd = handle.0;
        let tx = self.event_tx.clone();
        let clock_origin = self.clock_origin;
        if let Err(err) = thread::Builder::new()
            .name("aero-win-debug".to_owned())
            .spawn(move || {
                let info = format_window_debug_info(raw_hwnd as HWND);
                let _ = tx.try_send(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::WindowDebugInfo(info)),
                    at: now_sim(clock_origin),
                });
            })
        {
            let _ = self.event_tx.try_send(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::OsError(format!(
                    "failed to spawn debug-info worker: {err}"
                ))),
                at: now_sim(self.clock_origin),
            });
        }
    }

    fn query_pointer_position_async(&self, token: CommandToken) {
        let result = get_cursor_position()
            .map(RpcPayload::PointerPosition)
            .ok_or_else(|| PlatformError::OsError("GetCursorPos failed".to_owned()));
        let _ = self.event_tx.try_send(PlatformEvent::RpcResult {
            token,
            result,
            at: now_sim(self.clock_origin),
        });
    }

    fn adjust_volume_async(&self, token: CommandToken, op: VolumeOp) {
        let tx = self.event_tx.clone();
        let clock_origin = self.clock_origin;
        if let Err(err) = thread::Builder::new()
            .name("aero-win-vol".to_owned())
            .spawn(move || {
                let result = match crate::volume::apply_windows_volume_state(op) {
                    Ok((pct, muted)) => Ok(RpcPayload::VolumeAdjusted {
                        percent: Some(pct),
                        muted: Some(muted),
                    }),
                    Err(msg) => Err(PlatformError::OsError(msg)),
                };
                let _ = tx.try_send(PlatformEvent::RpcResult {
                    token,
                    result,
                    at: now_sim(clock_origin),
                });
            })
        {
            let _ = self.event_tx.try_send(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::OsError(format!(
                    "failed to spawn volume worker: {err}"
                ))),
                at: now_sim(self.clock_origin),
            });
        }
    }

    fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
        let tx = self.event_tx.clone();
        let clock_origin = self.clock_origin;
        if let Err(err) = thread::Builder::new()
            .name("aero-win-login".to_owned())
            .spawn(move || {
                let result = crate::login_item::set_aerogrid_login_item(enabled)
                    .map(|()| RpcPayload::LoginItemUpdated { enabled })
                    .map_err(PlatformError::OsError);
                let _ = tx.try_send(PlatformEvent::RpcResult {
                    token,
                    result,
                    at: now_sim(clock_origin),
                });
            })
        {
            let _ = self.event_tx.try_send(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::OsError(format!(
                    "failed to spawn login-item worker: {err}"
                ))),
                at: now_sim(self.clock_origin),
            });
        }
    }

    fn set_native_window_state_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) {
        let hwnd = handle.0 as HWND;
        let result = match op {
            NativeWindowStateOp::Minimize => {
                // SAFETY: Read-only kernel check verifying `hwnd` is still valid.
                if hwnd.is_null() || unsafe { IsWindow(hwnd) == 0 } {
                    Err(PlatformError::WindowGone)
                } else {
                    // SAFETY: Asynchronous `ShowWindowAsync(SW_MINIMIZE)` never blocks on hung targets.
                    let changed = unsafe { ShowWindowAsync(hwnd, SW_MINIMIZE) != 0 };
                    Ok(RpcPayload::NativeWindowStateApplied {
                        changed,
                        active: true,
                    })
                }
            }
            NativeWindowStateOp::SetFullscreen(requested) => {
                // SAFETY: Read-only kernel check verifying `hwnd` is still valid.
                if hwnd.is_null() || unsafe { IsWindow(hwnd) == 0 } {
                    self.evict_handle_caches(handle.0);
                    Err(PlatformError::WindowGone)
                } else if let Ok(mut saved) = self.fullscreen_saved.lock() {
                    let target = requested.unwrap_or_else(|| !saved.contains_key(&handle.0));
                    set_window_borderless_fullscreen(hwnd, target, &mut saved)
                        .map(|changed| RpcPayload::NativeWindowStateApplied {
                            changed,
                            active: target,
                        })
                        .map_err(PlatformError::OsError)
                } else {
                    Err(PlatformError::OsError(
                        "fullscreen state lock poisoned".to_owned(),
                    ))
                }
            }
        };
        let _ = self.event_tx.try_send(PlatformEvent::RpcResult {
            token,
            result,
            at: now_sim(self.clock_origin),
        });
    }

    fn on_runtime_config_changed(&self, cfg: RuntimeBackendConfig) {
        // Do NOT disable `WH_KEYBOARD_LL` suppression when `wm_active == false`:
        // `DaemonBrain` replaces the active keymap with `disabled_keymap` containing only
        // `enable on` / `enable toggle` bindings (e.g. `Alt+Shift+0`) so the user can re-enable.
        if self.hwnd != 0 {
            let hwnd = self.hwnd as HWND;
            // SAFETY: Thread-safe asynchronous `PostMessageW` toggling the 50 ms FFM `WM_TIMER` on Thread 2.
            unsafe {
                let _ = PostMessageW(
                    hwnd,
                    WM_APP_SET_FFM,
                    usize::from(cfg.focus_follows_mouse && cfg.wm_active),
                    0,
                );
            }
        }
    }

    fn update_tray_state(&self, state: TrayMenuState) {
        if let Ok(mut guard) = self.pending_tray_state.lock() {
            *guard = state;
        }
        if self.hwnd != 0 {
            let hwnd = self.hwnd as HWND;
            // SAFETY: Thread-safe asynchronous `PostMessageW` coalescing tray icon/tooltip updates onto Thread 2.
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_TRAY_UPDATE, 0, 0);
            }
        }
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        _timeout: Duration,
    ) -> RestoreSummary {
        // Ensure no in-flight cross-DPI Pass-2 worker races our restore pass.
        self.wait_dpi_workers_idle(Duration::from_millis(500));
        let mut restored: usize = 0;
        let mut failed: usize = 0;

        for entry in entries {
            let hwnd = entry.handle.0 as HWND;
            if hwnd.is_null() {
                failed = failed.saturating_add(1);
                continue;
            }

            // SAFETY: `IsWindow` is a safe read-only kernel check for window existence.
            let alive = unsafe { IsWindow(hwnd) != 0 };
            if !alive {
                self.evict_handle_caches(entry.handle.0);
                restored = restored.saturating_add(1);
                continue;
            }

            // Verify PID + process_start_time so recycled HWNDs/PIDs are never mutated.
            let mut pid: u32 = 0;
            // SAFETY: Thread-safe kernel metadata lookup borrowing `hwnd`; `pid` is a valid stack `u32`.
            let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
            let start_time = query_process_start_time(pid).unwrap_or(0);
            if (entry.pid != 0 && pid != entry.pid)
                || (entry.process_start_time != 0 && start_time != entry.process_start_time)
            {
                self.evict_handle_caches(entry.handle.0);
                restored = restored.saturating_add(1);
                continue;
            }

            if let Ok(mut saved) = self.fullscreen_saved.lock()
                && saved.contains_key(&entry.handle.0)
            {
                let _ = set_window_borderless_fullscreen(hwnd, false, &mut saved);
            }

            if let Ok(mut hidden) = self.self_hidden.lock() {
                hidden.remove(&entry.handle.0);
            }

            unhide_and_clear_zoom(hwnd);

            let insets = self.resolve_shadow_insets(entry.handle.0, hwnd);
            let outer = expand_rect_for_shadow(entry.restore_rect, insets);
            let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS | SWP_ASYNCWINDOWPOS;
            // SAFETY: `SetWindowPos` with `SWP_ASYNCWINDOWPOS` is safe from any thread and never sends synchronous messages to hung targets.
            let ok = unsafe {
                SetWindowPos(
                    hwnd,
                    ptr::null_mut(),
                    outer.x,
                    outer.y,
                    outer.width,
                    outer.height,
                    flags,
                )
            };
            if ok != 0 {
                set_dwm_transitions_disabled(hwnd, false);
                restored = restored.saturating_add(1);
            } else {
                failed = failed.saturating_add(1);
            }
        }

        RestoreSummary { restored, failed }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_message_pump_thread(
    event_tx: SyncSender<PlatformEvent>,
    shutdown_flag: Arc<AtomicBool>,
    topology_epoch: Arc<AtomicU64>,
    hook: Weak<KeyboardHookHandle>,
    self_hidden: Arc<Mutex<HashMap<u64, SimInstant>>>,
    shadow_cache: Arc<Mutex<HashMap<u64, ShadowInsets>>>,
    fullscreen_saved: Arc<Mutex<HashMap<u64, FullscreenSavedState>>>,
    pending_tray_state: Arc<Mutex<TrayMenuState>>,
    clock_origin: Instant,
    ready_tx: &SyncSender<Result<isize, String>>,
) {
    // Initialize STA COM on Thread 2 for public `IVirtualDesktopManager` queries.
    // Dropped after the message loop exits, clearing TLS VDM before `CoUninitialize`.
    let _com_guard = crate::shell_com::ComApartmentGuard::init_sta();

    let taskbar_msg_name = to_wide_null("TaskbarCreated");
    // SAFETY: Null-terminated UTF-16 string; thread-safe registration returning message ID.
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };

    let mut pump_state = MessagePumpState {
        event_tx,
        taskbar_created_msg,
        shutdown_flag,
        topology_epoch,
        hook,
        self_hidden,
        shadow_cache,
        fullscreen_saved,
        pending_tray_state,
        tray: WindowsTray::new(WM_APP_TRAY_CALLBACK),
        known_managed: HashSet::new(),
        pending_creates: PendingCreates::default(),
        clock_origin,
        wts_registered: false,
        ffm_enabled: false,
        last_ffm_point: None,
    };
    let _guard = PumpStateGuard::install(&mut pump_state);

    let class_name = to_wide_null("AeroGridDaemonMessageWindow");
    // SAFETY: Null module handle queries the current executable image instance.
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };

    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: ptr::null_mut(),
        hCursor: ptr::null_mut(),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };

    // SAFETY: `wc` is fully initialized with a valid `wnd_proc` and null-terminated class name.
    let _atom = unsafe { RegisterClassW(&raw const wc) };

    // Hidden top-level `WS_OVERLAPPEDWINDOW` — NEVER `HWND_MESSAGE` (misses broadcast messages),
    // and never call `ShowWindow`.
    let window_title = to_wide_null("AeroGrid Daemon");
    // SAFETY: Created on Thread 2 (owning queue) with null-terminated UTF-16 `class_name` and `window_title`; `wnd_proc` catches all panics; destroyed on `WM_CLOSE`/exit; null reports error via `ready_tx`.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        )
    };

    if hwnd.is_null() {
        let _ = ready_tx.send(Err(
            "CreateWindowExW failed for hidden top-level window".to_owned()
        ));
        return;
    }

    let initial_tray_state = pump_state
        .pending_tray_state
        .lock()
        .map_or_else(|_| initial_tray_state(), |g| g.clone());
    pump_state.tray.install(hwnd, &initial_tray_state);

    // SAFETY: `hwnd` is a live top-level window owned by Thread 2; unregistered before `DestroyWindow`/teardown.
    let wts_ok = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) != 0 };
    pump_state.wts_registered = wts_ok;

    let mut hooks: Vec<HWINEVENTHOOK> = Vec::with_capacity(WIN_EVENT_RANGES.len());
    for (ev_min, ev_max) in WIN_EVENT_RANGES {
        // SAFETY: `WINEVENT_OUTOFCONTEXT` delivers events on Thread 2's loop; non-null handles are stored in `hooks` and unhooked before exit; `win_event_proc` catches all panics.
        let h = unsafe {
            SetWinEventHook(
                ev_min,
                ev_max,
                ptr::null_mut(),
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !h.is_null() {
            hooks.push(h);
        }
    }

    let _ = ready_tx.send(Ok(hwnd as isize));

    let mut msg = MSG {
        hwnd: ptr::null_mut(),
        message: 0,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
    };

    loop {
        // SAFETY: Pumps Thread 2's message queue; `<= 0` exits on `WM_QUIT` or error.
        let ret = unsafe { GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        // SAFETY: Standard Win32 dispatch for `msg` returned by `GetMessageW`.
        unsafe {
            let _ = TranslateMessage(&raw const msg);
            let _ = DispatchMessageW(&raw const msg);
        }
    }

    pump_state.tray.remove(hwnd);

    if pump_state.wts_registered {
        pump_state.wts_registered = false;
        // SAFETY: `hwnd` was registered via `WTSRegisterSessionNotification` on Thread 2 and is unregistered here if still active on exit.
        unsafe {
            let _ = WTSUnRegisterSessionNotification(hwnd);
        }
    }

    for h in hooks {
        // SAFETY: Unhooks each `HWINEVENTHOOK` installed on Thread 2 above.
        unsafe {
            let _ = UnhookWinEvent(h);
        }
    }
}

fn window_creation_info_from_enumerated(
    win: &EnumeratedWin32Window,
    classification: &Win32Classification<'_>,
) -> WindowCreationInfo {
    let decision = classification.effective_decision();
    let app_id = classification.app.executable.clone();
    let app_name = app_id
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(app_id.as_str())
        .to_owned();
    let frame = visible_window_rect(win.handle.0 as HWND).unwrap_or_else(|| {
        Rect::new(
            win.snapshot.frame.left,
            win.snapshot.frame.top,
            win.snapshot
                .frame
                .right
                .saturating_sub(win.snapshot.frame.left),
            win.snapshot
                .frame
                .bottom
                .saturating_sub(win.snapshot.frame.top),
        )
    });
    WindowCreationInfo {
        handle: win.handle,
        pid: classification.app.pid,
        process_start_time: win.process_start_time,
        app_id,
        app_name,
        title: win.title.clone(),
        frame,
        is_rule_float: false,
        is_floating_default: matches!(decision, WindowDecision::Float | WindowDecision::Popup),
        is_native_fullscreen: classification.is_fullscreen,
        is_minimized: win.snapshot.iconic,
        is_app_hidden: false,
        is_xwayland: false,
    }
}

fn emit_full_refresh_on_pump(state: &mut MessagePumpState, epoch: u64) {
    state.pending_creates.0.clear();
    let monitors = enumerate_monitors();
    let _ = state
        .event_tx
        .try_send(PlatformEvent::MonitorTopologyChanged { epoch, monitors });

    let mut live_managed = HashSet::new();
    for win in enumerate_top_level_windows() {
        let classification = classify_win32_window_full(&win.snapshot);
        if classification.app.pid == 0 || !classification.effective_decision().is_managed() {
            continue;
        }
        let info = window_creation_info_from_enumerated(&win, &classification);
        live_managed.insert(info.handle.0);
        let _ = state.event_tx.try_send(PlatformEvent::WindowDiscovered {
            info: Box::new(info),
            at: now_sim(state.clock_origin),
        });
    }
    state.known_managed = live_managed;

    if let Ok(mut hidden) = state.self_hidden.lock() {
        hidden.retain(|&raw, _| {
            let hwnd = raw as HWND;
            // SAFETY: Read-only kernel check pruning dead handles from `self_hidden`.
            !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 }
        });
    }
    if let Ok(mut cache) = state.shadow_cache.lock() {
        cache.retain(|&raw, _| {
            let hwnd = raw as HWND;
            // SAFETY: Read-only kernel check pruning dead handles from `shadow_cache`.
            !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 }
        });
    }
    if let Ok(mut saved) = state.fullscreen_saved.lock() {
        saved.retain(|&raw, _| {
            let hwnd = raw as HWND;
            // SAFETY: Read-only kernel check pruning dead handles from `fullscreen_saved`.
            !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 }
        });
    }
}

fn unregister_wts_if_needed(state: &mut MessagePumpState, hwnd: HWND) {
    if state.wts_registered {
        state.wts_registered = false;
        // SAFETY: `hwnd` was registered via `WTSRegisterSessionNotification` on Thread 2 and is unregistered once before destruction/exit.
        unsafe {
            let _ = WTSUnRegisterSessionNotification(hwnd);
        }
    }
}

fn handle_wts_session_change(state: &MessagePumpState, w_param: WPARAM) {
    match w_param {
        WTS_SESSION_LOCK => {
            if let Some(hook) = state.hook.upgrade() {
                hook.reset_transient_input_state();
            }
            let _ = state.event_tx.try_send(PlatformEvent::SessionLocked {
                at: now_sim(state.clock_origin),
            });
        }
        WTS_SESSION_UNLOCK => {
            if let Some(hook) = state.hook.upgrade() {
                hook.reset_transient_input_state();
            }
            let _ = state.event_tx.try_send(PlatformEvent::SessionUnlocked {
                at: now_sim(state.clock_origin),
            });
        }
        WTS_REMOTE_CONNECT => {
            if let Some(hook) = state.hook.upgrade() {
                hook.reset_transient_input_state();
            }
            let epoch = state.topology_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            let _ = state
                .event_tx
                .try_send(PlatformEvent::FullRefreshRequested { epoch });
        }
        _ => {}
    }
}

// Settings are available even when paused, but require an authoritative snapshot.
fn initial_tray_state() -> TrayMenuState {
    TrayMenuState {
        active_workspace: "1".to_owned(),
        enabled: true,
        read_only: true,
        ..TrayMenuState::default()
    }
}

fn snapshot_tray_state(state: &MessagePumpState) -> TrayMenuState {
    state
        .pending_tray_state
        .lock()
        .map_or_else(|_| initial_tray_state(), |g| g.clone())
}

fn handle_tray_callback(state_ptr: *mut MessagePumpState, hwnd: HWND, l_param: LPARAM) {
    let mouse_msg = u32::try_from(l_param.cast_unsigned() & 0xFFFF).unwrap_or(0);
    if !matches!(mouse_msg, WM_LBUTTONUP | WM_RBUTTONUP | WM_CONTEXTMENU) {
        return;
    }
    let (latest_state, event_tx, clock_origin) = {
        // SAFETY: Thread 2 exclusively owns `MessagePumpState` while `PUMP_STATE` is non-null; borrow ends before `TrackPopupMenuEx`.
        let state = unsafe { &*state_ptr };
        (
            snapshot_tray_state(state),
            state.event_tx.clone(),
            state.clock_origin,
        )
    };
    if let Some(action) = WindowsTray::show_context_menu_for_state(hwnd, &latest_state) {
        let _ = event_tx.try_send(PlatformEvent::TrayAction {
            action,
            at: now_sim(clock_origin),
        });
    }
}

/// Starter TOML written only when neither `.aerogrid.toml` nor `.aerospace.toml` exists yet.
const STARTER_WINDOWS_CONFIG: &str = "\
# AeroGrid configuration file (Windows)
# Edit bindings and workspace rules, then run `aerogrid reload-config` (or use Settings).

[mode.main.binding]
alt-h = 'focus left'
alt-j = 'focus down'
alt-k = 'focus up'
alt-l = 'focus right'
";

/// Picks the target DPI for `target` from `monitors` by matching the monitor containing its
/// center (falling back to the nearest monitor center, then 96 DPI).
fn target_dpi_for_rect(target: Rect, monitors: &[MonitorInfo]) -> u32 {
    if monitors.is_empty() {
        return 96;
    }
    let cx = i64::from(target.x) + i64::from(target.width) / 2;
    let cy = i64::from(target.y) + i64::from(target.height) / 2;

    let selected = monitors
        .iter()
        .find(|m| {
            let left = i64::from(m.rect.x);
            let top = i64::from(m.rect.y);
            let right = left + i64::from(m.rect.width);
            let bottom = top + i64::from(m.rect.height);
            cx >= left && cx < right && cy >= top && cy < bottom
        })
        .or_else(|| {
            monitors.iter().min_by_key(|m| {
                let mcx = i64::from(m.rect.x) + i64::from(m.rect.width) / 2;
                let mcy = i64::from(m.rect.y) + i64::from(m.rect.height) / 2;
                let dx = cx - mcx;
                let dy = cy - mcy;
                dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
            })
        });

    selected.map_or(96, |m| {
        let scaled = (m.scale_factor * 96.0).round();
        if !scaled.is_finite() || scaled < 1.0 {
            96
        } else {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                let max_f = f64::from(u32::MAX);
                if scaled >= max_f {
                    u32::MAX
                } else {
                    scaled as u32
                }
            }
        }
    })
}

struct CrossDpiSettleCtx {
    op: WindowShowMoveOp,
    plan_id: u64,
    pid: u32,
    process_start_time: u64,
    target_dpi: u32,
    started_at_us: u64,
    event_tx: SyncSender<PlatformEvent>,
    topology_epoch: Arc<AtomicU64>,
    shutdown_requested: Arc<AtomicBool>,
    shutdown_cv: Arc<(Mutex<bool>, Condvar)>,
    self_hidden: Arc<Mutex<HashMap<u64, SimInstant>>>,
    shadow_cache: Arc<Mutex<HashMap<u64, ShadowInsets>>>,
    fullscreen_saved: Arc<Mutex<HashMap<u64, FullscreenSavedState>>>,
    clock_origin: Instant,
}

fn cross_dpi_identity_matches(ctx: &CrossDpiSettleCtx, hwnd: HWND) -> bool {
    let mut pid: u32 = 0;
    // SAFETY: Thread-safe kernel metadata lookup borrowing `hwnd`; `pid` is a valid stack `u32`.
    let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    if ctx.pid != 0 && pid != ctx.pid {
        return false;
    }
    if ctx.process_start_time != 0 {
        let actual = query_process_start_time(pid).unwrap_or(0);
        if actual != ctx.process_start_time {
            return false;
        }
    }
    true
}

fn evict_cross_dpi_caches(ctx: &CrossDpiSettleCtx) {
    if let Ok(mut hidden) = ctx.self_hidden.lock() {
        hidden.remove(&ctx.op.handle.0);
    }
    if let Ok(mut cache) = ctx.shadow_cache.lock() {
        cache.remove(&ctx.op.handle.0);
    }
    if let Ok(mut saved) = ctx.fullscreen_saved.lock() {
        saved.remove(&ctx.op.handle.0);
    }
}

fn dispatch_cross_dpi_pass2(ctx: &CrossDpiSettleCtx, hwnd: HWND) -> bool {
    const PASS2_FLAGS: u32 = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS | SWP_ASYNCWINDOWPOS;

    let insets = match compute_window_shadow_insets_opt(hwnd) {
        Some(measured) => {
            if let Ok(mut cache) = ctx.shadow_cache.lock() {
                cache.insert(ctx.op.handle.0, measured);
            }
            measured
        }
        None => ctx
            .shadow_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(&ctx.op.handle.0).copied())
            .unwrap_or_default(),
    };
    let outer = expand_rect_for_shadow(ctx.op.target_rect, insets);
    // SAFETY: `SetWindowPos` with `SWP_ASYNCWINDOWPOS` is safe from any thread, never blocks on hung queues, and validates `hwnd` internally.
    let swp_ok = unsafe {
        SetWindowPos(
            hwnd,
            ptr::null_mut(),
            outer.x,
            outer.y,
            outer.width,
            outer.height,
            PASS2_FLAGS,
        )
    };
    // SAFETY: Read-only kernel check distinguishing destroyed window from transient failure.
    if swp_ok == 0 && unsafe { IsWindow(hwnd) == 0 } {
        evict_cross_dpi_caches(ctx);
        let _ = ctx.event_tx.try_send(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::WindowGone {
                handle: ctx.op.handle,
                tx_gen: ctx.op.tx_gen,
            },
            at: now_sim(ctx.clock_origin),
        });
        return false;
    }
    true
}

/// Off-Brain Pass 1 → Pass 2 settle worker driven by [`CrossDpiMoveState`].
///
/// Uses `Condvar::wait_timeout(16 ms)` (zero `std::thread::sleep`, zero busy-spin, wakes
/// immediately on `WindowsBackend::drop`).
fn run_cross_dpi_settle_worker(ctx: &CrossDpiSettleCtx) {
    const POLL_INTERVAL: Duration = Duration::from_millis(16);

    let hwnd = ctx.op.handle.0 as HWND;
    let mut fsm = CrossDpiMoveState::start_pass1(
        ctx.op.handle.0,
        ctx.plan_id,
        ctx.op.topology_epoch,
        ctx.target_dpi,
        true,
        ctx.op.target_rect,
        ctx.started_at_us,
    );

    loop {
        if ctx.shutdown_requested.load(Ordering::Acquire) {
            return;
        }
        let Ok(guard) = ctx.shutdown_cv.0.lock() else {
            return;
        };
        if *guard {
            return;
        }
        let _ = ctx.shutdown_cv.1.wait_timeout(guard, POLL_INTERVAL);
        if ctx.shutdown_requested.load(Ordering::Acquire) {
            return;
        }

        // SAFETY: Read-only kernel check verifying `hwnd` is still a valid window handle.
        let alive = !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 };
        if !alive || !cross_dpi_identity_matches(ctx, hwnd) {
            evict_cross_dpi_caches(ctx);
            let _ = ctx.event_tx.try_send(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::WindowGone {
                    handle: ctx.op.handle,
                    tx_gen: ctx.op.tx_gen,
                },
                at: now_sim(ctx.clock_origin),
            });
            return;
        }

        let live_epoch = ctx.topology_epoch.load(Ordering::Acquire);
        let _ = fsm.invalidate_if_stale(ctx.op.handle.0, ctx.plan_id, live_epoch);

        // SAFETY: Read-only DPI lookup for live `hwnd`; returns 0 on error or invalid handle.
        let current_dpi = unsafe { GetDpiForWindow(hwnd) };
        let observed = visible_window_rect(hwnd).unwrap_or(ctx.op.target_rect);
        let now_us = now_sim(ctx.clock_origin).0;

        match fsm.poll(now_us, current_dpi, observed) {
            CrossDpiAction::Wait => {}
            CrossDpiAction::DispatchPass2 => {
                if !dispatch_cross_dpi_pass2(ctx, hwnd) {
                    return;
                }
            }
            CrossDpiAction::Cancelled => {
                let _ = ctx.event_tx.try_send(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::DroppedStaleEpoch {
                        handle: ctx.op.handle,
                        tx_gen: ctx.op.tx_gen,
                    },
                    at: now_sim(ctx.clock_origin),
                });
                return;
            }
            CrossDpiAction::Complete | CrossDpiAction::DeadlineExpired => {
                let _ = ctx.event_tx.try_send(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::Applied {
                        handle: ctx.op.handle,
                        tx_gen: ctx.op.tx_gen,
                        observed_rect: observed,
                    },
                    at: now_sim(ctx.clock_origin),
                });
                return;
            }
        }
    }
}

struct CountPidWindowsCtx {
    target_pid: u32,
    count: usize,
}

// SAFETY: Win32 `WNDENUMPROC` callback invoked synchronously inside `count_visible_top_level_windows_for_pid`; body is wrapped in `catch_unwind` so panics never unwind across FFI.
unsafe extern "system" fn count_pid_windows_proc(hwnd: HWND, data: LPARAM) -> BOOL {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data == 0 || hwnd.is_null() {
            return 1;
        }
        // SAFETY: `data` points to the live `CountPidWindowsCtx` on the caller's stack for this synchronous single-threaded enumeration.
        let ctx = unsafe { &mut *(data as *mut CountPidWindowsCtx) };
        // SAFETY: Read-only kernel checks validating `hwnd` and its visibility.
        if unsafe { IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) == 0 } {
            return 1;
        }
        let mut pid: u32 = 0;
        // SAFETY: Thread-safe kernel metadata lookup borrowing `hwnd`; `pid` is a valid stack `u32`.
        let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        if pid == ctx.target_pid {
            ctx.count = ctx.count.saturating_add(1);
        }
        1
    }));
    result.unwrap_or(0)
}

fn count_visible_top_level_windows_for_pid(target_pid: u32) -> usize {
    if target_pid == 0 {
        return 0;
    }
    let mut ctx = CountPidWindowsCtx {
        target_pid,
        count: 0,
    };
    let user_data = (&raw mut ctx) as LPARAM;
    // SAFETY: `ctx` lives for the synchronous `EnumWindows` call; `count_pid_windows_proc` catches all panics and retains no OS handles.
    let _ok = unsafe { EnumWindows(Some(count_pid_windows_proc), user_data) };
    ctx.count
}

fn resolve_windows_config_path(
    explicit: Option<&Path>,
    userprofile: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = explicit
        && !path.as_os_str().is_empty()
    {
        return Some(path.to_path_buf());
    }
    let home = userprofile?;
    let aerogrid = home.join(".aerogrid.toml");
    if aerogrid.exists() {
        return Some(aerogrid);
    }
    let aerospace = home.join(".aerospace.toml");
    if aerospace.exists() {
        return Some(aerospace);
    }
    Some(aerogrid)
}

fn ensure_starter_config_exists(path: &Path) -> std::io::Result<()> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file.write_all(STARTER_WINDOWS_CONFIG.as_bytes()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn shell_execute_open(file: *const u16, params: *const u16) -> bool {
    let verb = to_wide_null("open");
    let mut info = ShellExecuteInfoW {
        cbSize: u32::try_from(std::mem::size_of::<ShellExecuteInfoW>()).unwrap_or(0),
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: ptr::null_mut(),
        lpVerb: verb.as_ptr(),
        lpFile: file,
        lpParameters: params,
        lpDirectory: ptr::null(),
        nShow: SW_SHOWNORMAL,
        hInstApp: ptr::null_mut(),
        lpIDList: ptr::null_mut(),
        lpClass: ptr::null(),
        hkeyClass: ptr::null_mut(),
        dwHotKey: 0,
        hIconOrMonitor: ptr::null_mut(),
        hProcess: ptr::null_mut(),
    };
    // SAFETY: Runs off Thread 2 with `SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI`; UTF-16 buffers outlive call; `cbSize` matches struct; `SEE_MASK_NOCLOSEPROCESS` is unset so we do not own `hProcess`; 0 indicates failure.
    unsafe { ShellExecuteExW(&raw mut info) != 0 }
}

pub fn open_config_file(explicit_path: Option<&Path>) {
    let _com_guard = crate::shell_com::ComApartmentGuard::init_sta();
    let userprofile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let Some(path) = resolve_windows_config_path(explicit_path, userprofile.as_deref()) else {
        return;
    };
    if !path.is_absolute() {
        return;
    }
    if !path.exists() {
        let _ = ensure_starter_config_exists(&path);
    }
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() && !meta.file_type().is_symlink() => {}
        _ => return,
    }
    let is_toml = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
    if is_toml {
        let file_wide = os_str_to_wide_null(path.as_os_str());
        if shell_execute_open(file_wide.as_ptr(), ptr::null()) {
            return;
        }
    }
    // Fall back to `%SystemRoot%\System32\notepad.exe` when no `.toml` association is registered
    // (or for non-`.toml` explicit config paths) so `"open"` never executes arbitrary files.
    let system_root =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let notepad_path = system_root.join("System32").join("notepad.exe");
    let _ = std::process::Command::new(notepad_path).arg(&path).spawn();
}

fn set_ffm_timer_enabled(state: &mut MessagePumpState, hwnd: HWND, enabled: bool) {
    if enabled {
        if !state.ffm_enabled {
            state.ffm_enabled = true;
            state.last_ffm_point = get_cursor_position();
            // SAFETY: Installs a 50 ms `WM_TIMER` on Thread 2's owned `hwnd`; killed on disable or `WM_DESTROY`.
            unsafe {
                let _ = SetTimer(hwnd, FFM_TIMER_ID, FFM_POLL_INTERVAL_MS, None);
            }
        }
    } else if state.ffm_enabled {
        state.ffm_enabled = false;
        state.last_ffm_point = None;
        // SAFETY: Stops the FFM `WM_TIMER` previously installed on Thread 2's owned `hwnd`.
        unsafe {
            let _ = KillTimer(hwnd, FFM_TIMER_ID);
        }
    }
}

fn poll_ffm_cursor(state: &mut MessagePumpState) {
    const VK_LBUTTON: i32 = 0x01;
    const VK_RBUTTON: i32 = 0x02;
    const VK_MBUTTON: i32 = 0x04;
    if !state.ffm_enabled {
        return;
    }
    // Suppress focus-follows-mouse while any mouse button is held (drag/selection/resize).
    // SAFETY: Read-only Win32 key-state query; negative `i16` (high bit `0x8000`) indicates the button is currently pressed.
    let mouse_down = unsafe {
        GetAsyncKeyState(VK_LBUTTON) < 0
            || GetAsyncKeyState(VK_RBUTTON) < 0
            || GetAsyncKeyState(VK_MBUTTON) < 0
    };
    if mouse_down {
        return;
    }
    if let Some(point) = get_cursor_position()
        && state.last_ffm_point != Some(point)
    {
        state.last_ffm_point = Some(point);
        let hit = hit_test_window_at(point);
        let _ = state.event_tx.try_send(PlatformEvent::PointerMoved {
            point,
            hit,
            at: now_sim(state.clock_origin),
        });
    }
}

#[allow(clippy::too_many_lines)]
// SAFETY: Win32 `WNDPROC` callback invoked on Thread 2; body is wrapped in `catch_unwind` so panics never unwind across FFI.
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let state_ptr = PUMP_STATE.with(Cell::get);
        if !state_ptr.is_null() {
            // Handle tray context-menu callbacks before taking `&mut MessagePumpState`
            // so `TrackPopupMenuEx`'s nested modal loop can never alias `&mut`.
            if msg == WM_APP_TRAY_CALLBACK {
                handle_tray_callback(state_ptr, hwnd, l_param);
                return 0;
            }

            // SAFETY: Thread 2 exclusively owns `MessagePumpState` while `PUMP_STATE` is non-null.
            let state = unsafe { &mut *state_ptr };

            if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
                crate::shell_com::clear_thread_local_vdm();
                let latest_state = snapshot_tray_state(state);
                state
                    .tray
                    .reinstall_after_explorer_restart(hwnd, &latest_state);
                let epoch = state.topology_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                let _ = state
                    .event_tx
                    .try_send(PlatformEvent::FullRefreshRequested { epoch });
                return 0;
            }

            match msg {
                WM_APP_FULL_REFRESH => {
                    let epoch = u64::try_from(w_param).unwrap_or(u64::MAX);
                    emit_full_refresh_on_pump(state, epoch);
                    return 0;
                }
                WM_APP_TRAY_UPDATE => {
                    let latest_state = snapshot_tray_state(state);
                    state.tray.update(hwnd, &latest_state);
                    return 0;
                }
                WM_APP_SET_FFM => {
                    set_ffm_timer_enabled(state, hwnd, w_param != 0);
                    return 0;
                }
                WM_TIMER if w_param == FFM_TIMER_ID => {
                    poll_ffm_cursor(state);
                    return 0;
                }
                WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => {
                    if let Ok(mut cache) = state.shadow_cache.lock() {
                        cache.clear();
                    }
                    let epoch = state.topology_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                    let monitors = enumerate_monitors();
                    let _ = state
                        .event_tx
                        .try_send(PlatformEvent::MonitorTopologyChanged { epoch, monitors });
                    return 0;
                }
                WM_POWERBROADCAST => {
                    let epoch = state.topology_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                    let _ = state
                        .event_tx
                        .try_send(PlatformEvent::FullRefreshRequested { epoch });
                    return 0;
                }
                WM_WTSSESSION_CHANGE => {
                    handle_wts_session_change(state, w_param);
                    return 0;
                }
                WM_CLOSE => {
                    // Scope `&mut MessagePumpState` before `DestroyWindow` so synchronous `WM_DESTROY` reentrancy cannot alias it.
                    {
                        state.shutdown_flag.store(true, Ordering::Release);
                        let _ = state.event_tx.try_send(PlatformEvent::ShutdownRequested);
                        set_ffm_timer_enabled(state, hwnd, false);
                        state.tray.remove(hwnd);
                        unregister_wts_if_needed(state, hwnd);
                    }
                    // SAFETY: Called on Thread 2, the owning thread of `hwnd`, with no live `&mut MessagePumpState` borrow.
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_ENDSESSION => {
                    let is_ending = w_param != 0;
                    if is_ending {
                        let is_closeapp = (l_param.cast_unsigned() & ENDSESSION_CLOSEAPP) != 0;
                        state.shutdown_flag.store(true, Ordering::Release);
                        let _ = state.event_tx.try_send(PlatformEvent::ShutdownRequested);
                        if !is_closeapp {
                            // OS logoff / shutdown: exit promptly without stalling reboot.
                            // SAFETY: Called on Thread 2 to terminate its message loop.
                            unsafe {
                                PostQuitMessage(0);
                            }
                        }
                    }
                    return 0;
                }
                WM_DESTROY => {
                    set_ffm_timer_enabled(state, hwnd, false);
                    state.tray.remove(hwnd);
                    unregister_wts_if_needed(state, hwnd);
                    // SAFETY: Called on Thread 2 to terminate its message loop cleanly.
                    unsafe {
                        PostQuitMessage(0);
                    }
                    return 0;
                }
                _ => {}
            }
        }

        // SAFETY: Delegates unhandled window messages to the default Win32 procedure.
        unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
    }));

    result.unwrap_or_else(|_| {
        // SAFETY: Never unwind across FFI; fall back to `DefWindowProcW` on panic.
        unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
    })
}

fn handle_object_show_event(state: &mut MessagePumpState, hwnd: HWND, event: u32) {
    if hwnd.is_null() {
        return;
    }
    let raw_handle = hwnd as usize as u64;
    if state.known_managed.contains(&raw_handle) {
        return;
    }
    let is_self_hidden = state
        .self_hidden
        .lock()
        .is_ok_and(|hidden| hidden.contains_key(&raw_handle));
    if is_self_hidden {
        return;
    }
    if let Some(win) = snapshot_window(hwnd) {
        let classification = classify_win32_window_full(&win.snapshot);
        let managed = classification.effective_decision().is_managed();
        let app_cloaked = win.snapshot.cloak_bits == DWM_CLOAKED_APP;
        let shell_or_other_cloaked = win.snapshot.cloak_bits != 0 && !app_cloaked;
        // CREATE may arrive before the first nonempty frame, before visibility, or while
        // app-cloaked (`DWM_CLOAKED_APP`) during WinUI 3 / Electron startup. Never carry a
        // minimized or shell/virtual-desktop-cloaked window into a restore.
        let created = state.pending_creates.observe_with_cloak(
            event,
            raw_handle,
            (win.snapshot.host.pid, win.process_start_time),
            !managed && !win.snapshot.iconic && !shell_or_other_cloaked,
            app_cloaked,
        );
        if managed && classification.app.pid != 0 {
            let info = window_creation_info_from_enumerated(&win, &classification);
            state.known_managed.insert(raw_handle);
            let at = now_sim(state.clock_origin);
            let _ = state.event_tx.try_send(if created {
                PlatformEvent::WindowCreated { info, at }
            } else {
                PlatformEvent::WindowDiscovered {
                    info: Box::new(info),
                    at,
                }
            });
        }
    }
}

fn handle_location_change_event(state: &MessagePumpState, hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    let raw_handle = hwnd as usize as u64;
    if !state.known_managed.contains(&raw_handle) {
        return;
    }
    let is_self_hidden = state
        .self_hidden
        .lock()
        .is_ok_and(|hidden| hidden.contains_key(&raw_handle));
    // SAFETY: Read-only kernel check for minimized state.
    if is_self_hidden || unsafe { IsIconic(hwnd) != 0 } {
        return;
    }
    if let Some(rect) = visible_window_rect(hwnd) {
        // SAFETY: Lock-free kernel key-state read for `VK_LBUTTON` (0x01).
        let lbutton = unsafe { GetAsyncKeyState(0x01) };
        let left_mouse_down = (lbutton.cast_unsigned() & 0x8000) != 0;
        let _ = state
            .event_tx
            .try_send(PlatformEvent::WindowGeometryObserved {
                handle: PlatformWindowHandle(raw_handle),
                rect,
                left_mouse_down,
                at: now_sim(state.clock_origin),
            });
    }
}

/// Classifies an `EVENT_SYSTEM_FOREGROUND` notification against `self_hidden`.
///
/// Returns `true` (`explicit_user_click`) only when `raw` was hidden by `AeroGrid` at least
/// [`SELF_HIDE_BOUNCE_GRACE_US`] ago (e.g., user Alt+Tabbed or clicked the taskbar to
/// reactivate a window on an inactive workspace), removing it from `self_hidden`.
///
/// If `raw` was just hidden within [`SELF_HIDE_BOUNCE_GRACE_US`], it is an async Windows
/// Z-order fallback bounce while minimizing the outgoing workspace: keep `raw` in
/// `self_hidden` (so its in-flight `EVENT_SYSTEM_MINIMIZESTART` stays suppressed) and
/// return `false` so `FocusEchoFsm` absorbs the bounce.
fn classify_foreground_self_hidden(
    self_hidden: &mut HashMap<u64, SimInstant>,
    raw: u64,
    now: SimInstant,
) -> bool {
    let Some(&hidden_at) = self_hidden.get(&raw) else {
        return false;
    };
    if now.0.saturating_sub(hidden_at.0) < SELF_HIDE_BOUNCE_GRACE_US {
        return false;
    }
    let _ = self_hidden.remove(&raw);
    true
}

#[allow(clippy::too_many_lines)]
// SAFETY: Win32 `WINEVENTPROC` callback invoked on Thread 2; body is wrapped in `catch_unwind` so panics never unwind across FFI.
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Only handle top-level window object events (OBJID_WINDOW == 0 && CHILDID_SELF == 0) except desktop switch.
        if event != EVENT_SYSTEM_DESKTOPSWITCH && (id_object != 0 || id_child != 0) {
            return;
        }

        let state_ptr = PUMP_STATE.with(Cell::get);
        if state_ptr.is_null() {
            return;
        }
        // SAFETY: Thread 2 exclusively owns `MessagePumpState` while `PUMP_STATE` is non-null.
        let state = unsafe { &mut *state_ptr };

        // Only drop pending creates on destroy or minimize-before-show — NOT on pre-show
        // `EVENT_OBJECT_HIDE`, which Electron/Chromium emit during `BrowserWindow({ show: false })`
        // initialization before the window is ever shown or managed.
        if matches!(event, EVENT_OBJECT_DESTROY | EVENT_SYSTEM_MINIMIZESTART) {
            state.pending_creates.0.remove(&(hwnd as usize as u64));
        }
        match event {
            EVENT_SYSTEM_DESKTOPSWITCH => {
                if let Some(hook) = state.hook.upgrade() {
                    hook.reset_transient_input_state();
                }
                let epoch = state.topology_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                let _ = state
                    .event_tx
                    .try_send(PlatformEvent::FullRefreshRequested { epoch });
            }
            EVENT_SYSTEM_MOVESIZESTART => {
                if !hwnd.is_null() {
                    let raw_handle = hwnd as usize as u64;
                    if state.known_managed.contains(&raw_handle) {
                        // SAFETY: Lock-free kernel key-state read for `VK_MENU` (Alt, 0x12).
                        let alt_state = unsafe { GetAsyncKeyState(0x12) };
                        let alt_held = (alt_state.cast_unsigned() & 0x8000) != 0;
                        let alt_move_start = if alt_held {
                            visible_window_rect(hwnd)
                        } else {
                            None
                        };
                        let _ = state.event_tx.try_send(PlatformEvent::UserDragStarted {
                            handle: PlatformWindowHandle(raw_handle),
                            alt_move_start,
                            at: now_sim(state.clock_origin),
                        });
                    }
                }
            }
            EVENT_SYSTEM_MOVESIZEEND => {
                if !hwnd.is_null() {
                    let raw_handle = hwnd as usize as u64;
                    if state.known_managed.contains(&raw_handle)
                        && let Some(final_rect) = visible_window_rect(hwnd)
                    {
                        let _ = state.event_tx.try_send(PlatformEvent::UserDragEnded {
                            move_only: false,
                            handle: PlatformWindowHandle(raw_handle),
                            final_rect,
                            pointer: get_cursor_position(),
                            at: now_sim(state.clock_origin),
                        });
                    }
                }
            }
            EVENT_SYSTEM_MINIMIZESTART => {
                if !hwnd.is_null() {
                    let raw_handle = hwnd as usize as u64;
                    let is_self_hidden = state
                        .self_hidden
                        .lock()
                        .is_ok_and(|hidden| hidden.contains_key(&raw_handle));
                    if !is_self_hidden && state.known_managed.contains(&raw_handle) {
                        let _ = state.event_tx.try_send(PlatformEvent::WindowStateChanged {
                            handle: PlatformWindowHandle(raw_handle),
                            is_native_fullscreen: None,
                            is_minimized: Some(true),
                            is_app_hidden: None,
                            at: now_sim(state.clock_origin),
                        });
                    }
                }
            }
            EVENT_SYSTEM_MINIMIZEEND => {
                if !hwnd.is_null() {
                    let raw_handle = hwnd as usize as u64;
                    if let Ok(mut hidden) = state.self_hidden.lock() {
                        hidden.remove(&raw_handle);
                    }
                    if state.known_managed.contains(&raw_handle) {
                        let _ = state.event_tx.try_send(PlatformEvent::WindowStateChanged {
                            handle: PlatformWindowHandle(raw_handle),
                            is_native_fullscreen: None,
                            is_minimized: Some(false),
                            is_app_hidden: None,
                            at: now_sim(state.clock_origin),
                        });
                    }
                }
            }
            EVENT_SYSTEM_FOREGROUND => {
                let now = now_sim(state.clock_origin);
                handle_object_show_event(state, hwnd, event);
                let (handle, explicit_user_click) = if hwnd.is_null() {
                    (None, false)
                } else {
                    let raw = hwnd as usize as u64;
                    let explicit = state.self_hidden.lock().is_ok_and(|mut hidden| {
                        classify_foreground_self_hidden(&mut hidden, raw, now)
                    });
                    (Some(PlatformWindowHandle(raw)), explicit)
                };
                let _ = state.event_tx.try_send(PlatformEvent::WindowFocused {
                    handle,
                    explicit_user_click,
                    at: now,
                });
            }
            EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED => {
                handle_object_show_event(state, hwnd, event);
            }
            EVENT_OBJECT_HIDE => {
                if !hwnd.is_null() {
                    let raw_handle = hwnd as usize as u64;
                    let is_self_hidden = state
                        .self_hidden
                        .lock()
                        .is_ok_and(|hidden| hidden.contains_key(&raw_handle));
                    // Apps that hide to the system tray on close (e.g. Steam, Stream Deck)
                    // emit `EVENT_OBJECT_HIDE` without `EVENT_OBJECT_DESTROY`. Untrack them
                    // immediately so remaining windows re-tile to fill the gap.
                    if !is_self_hidden && state.known_managed.remove(&raw_handle) {
                        if let Ok(mut cache) = state.shadow_cache.lock() {
                            cache.remove(&raw_handle);
                        }
                        if let Ok(mut saved) = state.fullscreen_saved.lock() {
                            saved.remove(&raw_handle);
                        }
                        let _ = state.event_tx.try_send(PlatformEvent::WindowDestroyed {
                            handle: PlatformWindowHandle(raw_handle),
                            at: now_sim(state.clock_origin),
                        });
                    }
                }
            }
            EVENT_OBJECT_DESTROY => {
                if !hwnd.is_null() {
                    let raw_handle = hwnd as usize as u64;
                    if let Ok(mut hidden) = state.self_hidden.lock() {
                        hidden.remove(&raw_handle);
                    }
                    if let Ok(mut cache) = state.shadow_cache.lock() {
                        cache.remove(&raw_handle);
                    }
                    if let Ok(mut saved) = state.fullscreen_saved.lock() {
                        saved.remove(&raw_handle);
                    }
                    if state.known_managed.remove(&raw_handle) {
                        let _ = state.event_tx.try_send(PlatformEvent::WindowDestroyed {
                            handle: PlatformWindowHandle(raw_handle),
                            at: now_sim(state.clock_origin),
                        });
                    }
                }
            }
            EVENT_OBJECT_LOCATIONCHANGE => handle_location_change_event(state, hwnd),
            EVENT_OBJECT_NAMECHANGE if !hwnd.is_null() => {
                let raw_handle = hwnd as usize as u64;
                if state.known_managed.contains(&raw_handle)
                    && let Some(title) = read_foreign_window_title(hwnd)
                {
                    let _ = state.event_tx.try_send(PlatformEvent::WindowTitleChanged {
                        handle: PlatformWindowHandle(raw_handle),
                        title,
                        at: now_sim(state.clock_origin),
                    });
                }
            }
            _ => {}
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero_platform::{CompiledBinding, KeyModifiers, LogicalKey, PhysicalKey};

    #[test]
    fn launch_requires_create_and_cannot_replay_on_restore_or_handle_reuse() {
        let mut pending = PendingCreates::default();
        let owner = (42, 1234);
        assert!(pending.observe(EVENT_OBJECT_CREATE, 1, owner, false));
        assert!(!pending.observe(EVENT_SYSTEM_FOREGROUND, 1, owner, false));
        assert!(!pending.observe(EVENT_OBJECT_CREATE, 2, owner, true));
        assert!(pending.observe(EVENT_OBJECT_SHOW, 2, owner, false));
        assert!(!pending.observe(EVENT_OBJECT_SHOW, 2, owner, false));
        assert!(!pending.observe(EVENT_OBJECT_CREATE, 3, owner, true));
        assert!(!pending.observe(EVENT_OBJECT_UNCLOAKED, 3, owner, false));
        assert!(!pending.observe(EVENT_OBJECT_CREATE, 4, owner, true));
        assert!(!pending.observe(EVENT_OBJECT_SHOW, 4, (42, 5678), false));

        // Electron/Chromium startup: CREATE -> unmanaged SHOW (0x0 / disabled) -> managed FOREGROUND.
        assert!(!pending.observe_with_cloak(EVENT_OBJECT_CREATE, 5, owner, true, false));
        assert!(!pending.observe_with_cloak(EVENT_OBJECT_SHOW, 5, owner, true, false));
        assert!(pending.observe_with_cloak(EVENT_SYSTEM_FOREGROUND, 5, owner, false, false));
        assert!(!pending.observe_with_cloak(EVENT_SYSTEM_FOREGROUND, 5, owner, false, false));

        // Win11 WinUI 3 / UWP startup: CREATE (DWM_CLOAKED_APP) -> SHOW (still cloaked) -> UNCLOAKED (managed).
        assert!(!pending.observe_with_cloak(EVENT_OBJECT_CREATE, 6, owner, true, true));
        assert!(!pending.observe_with_cloak(EVENT_OBJECT_SHOW, 6, owner, true, true));
        assert!(pending.observe_with_cloak(EVENT_OBJECT_UNCLOAKED, 6, owner, false, false));
        assert!(!pending.observe_with_cloak(EVENT_OBJECT_UNCLOAKED, 6, owner, false, false));
    }

    #[test]
    fn windows_backend_lifecycle_capabilities_refresh_and_bindings() {
        let (tx, rx) = mpsc::sync_channel::<PlatformEvent>(256);
        let backend = match WindowsBackend::new(tx) {
            Ok(b) => b,
            Err(err) => panic!("WindowsBackend::new failed: {err}"),
        };

        let caps = backend.capabilities();
        assert!(caps.contains(BackendCapabilities::MODAL_SINGLE_KEYS));
        assert!(caps.contains(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD));
        assert!(caps.contains(BackendCapabilities::POINTER_WARP));
        assert!(caps.contains(BackendCapabilities::VOLUME_CONTROL));
        assert!(caps.contains(BackendCapabilities::WORKSPACE_CLEAN_UNMAP));

        backend.request_full_refresh(1);

        let deadline = Duration::from_secs(2);
        let mut saw_topology = false;
        while let Ok(ev) = rx.recv_timeout(deadline) {
            if let PlatformEvent::MonitorTopologyChanged { epoch, monitors } = ev {
                assert_eq!(epoch, 1);
                assert_ne!(monitors.len(), 0);
                saw_topology = true;
                break;
            }
        }
        assert!(
            saw_topology,
            "expected MonitorTopologyChanged event from request_full_refresh(1)"
        );

        // Drain discovery events emitted by request_full_refresh before testing RPC ack.
        while rx.try_recv().is_ok() {}

        let keymap = Arc::new(CompiledKeymap {
            mode: "main".to_owned(),
            bindings: vec![CompiledBinding {
                id: 7,
                raw_notation: "alt-h".to_owned(),
                modifiers: KeyModifiers::ALT,
                logical_key: LogicalKey("h".to_owned()),
                ansi_physical_key: PhysicalKey::H,
                repeatable: false,
            }],
        });
        backend.set_active_bindings_async(CommandToken(42), "main", keymap);

        let mut saw_bindings_ack = false;
        while let Ok(ev) = rx.recv_timeout(deadline) {
            if let PlatformEvent::RpcResult {
                token,
                result: Ok(RpcPayload::BindingsApplied { mode, warnings }),
                ..
            } = ev
            {
                assert_eq!(token, CommandToken(42));
                assert_eq!(mode, "main");
                assert_eq!(warnings.len(), 0);
                saw_bindings_ack = true;
                break;
            }
        }
        assert!(
            saw_bindings_ack,
            "expected RpcResult(BindingsApplied) from set_active_bindings_async"
        );

        // Clean drop must join hook + mask injector + Win32 message pump threads with zero hang.
        drop(backend);
    }

    #[test]
    fn windows_backend_rpc_pointer_position_and_window_titles() {
        let (tx, rx) = mpsc::sync_channel::<PlatformEvent>(64);
        let backend = match WindowsBackend::new(tx) {
            Ok(b) => b,
            Err(err) => panic!("WindowsBackend::new failed: {err}"),
        };

        let deadline = Duration::from_secs(2);

        backend.query_pointer_position_async(CommandToken(101));
        let mut saw_pointer = false;
        while let Ok(ev) = rx.recv_timeout(deadline) {
            if let PlatformEvent::RpcResult {
                token: CommandToken(101),
                result: Ok(RpcPayload::PointerPosition(_)),
                ..
            } = ev
            {
                saw_pointer = true;
                break;
            }
        }
        assert!(
            saw_pointer,
            "expected RpcResult(PointerPosition) from query_pointer_position_async"
        );

        let dummy_handle = PlatformWindowHandle(0);
        backend.fetch_window_titles_async(CommandToken(102), vec![dummy_handle]);
        let mut saw_titles = false;
        while let Ok(ev) = rx.recv_timeout(deadline) {
            if let PlatformEvent::RpcResult {
                token: CommandToken(102),
                result: Ok(RpcPayload::WindowTitles(titles)),
                ..
            } = ev
            {
                assert_eq!(titles, vec![(dummy_handle, None)]);
                saw_titles = true;
                break;
            }
        }
        assert!(
            saw_titles,
            "expected RpcResult(WindowTitles) from fetch_window_titles_async"
        );

        drop(backend);
    }

    #[test]
    fn dispatch_show_and_hide_on_invalid_hwnd_emit_window_gone() {
        use aero_platform::HideMethod;

        let (tx, rx) = mpsc::sync_channel::<PlatformEvent>(64);
        let backend = match WindowsBackend::new(tx) {
            Ok(b) => b,
            Err(err) => panic!("WindowsBackend::new failed: {err}"),
        };

        let dead = PlatformWindowHandle(0xDEAD_BEEF);
        backend.dispatch_show_and_move(
            1,
            vec![WindowShowMoveOp {
                handle: dead,
                tx_gen: 11,
                topology_epoch: 1,
                unhide: true,
                target_rect: Rect::new(0, 0, 800, 600),
                is_floating: false,
                is_native_fullscreen: false,
                cross_dpi_move: false,
            }],
        );
        backend.dispatch_hide_and_focus(
            2,
            vec![WindowHideOp {
                handle: dead,
                tx_gen: 12,
                topology_epoch: 1,
                method: HideMethod::Win32Cloak,
                park_position: None,
                corner_attempt: None,
                resize_park: None,
                restore_rect: Rect::new(0, 0, 800, 600),
            }],
            None,
        );

        let deadline = Duration::from_secs(2);
        let mut saw_show_gone = false;
        let mut saw_hide_gone = false;
        while !(saw_show_gone && saw_hide_gone) {
            match rx.recv_timeout(deadline) {
                Ok(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::WindowGone { handle, tx_gen },
                    ..
                }) => {
                    if handle == dead && tx_gen == 11 {
                        saw_show_gone = true;
                    } else if handle == dead && tx_gen == 12 {
                        saw_hide_gone = true;
                    }
                }
                Ok(_) => {}
                Err(err) => panic!("timed out waiting for WindowGone outcomes: {err}"),
            }
        }
        assert!(saw_show_gone);
        assert!(saw_hide_gone);

        drop(backend);
    }

    #[test]
    fn classify_foreground_self_hidden_absorbs_recent_hide_bounce_and_allows_alt_tab() {
        let mut self_hidden = HashMap::new();
        let hwnd_sibling: u64 = 0x1001;
        let hwnd_inactive_ws: u64 = 0x2002;
        let hwnd_visible: u64 = 0x3003;

        self_hidden.insert(hwnd_inactive_ws, SimInstant(1_000_000));
        self_hidden.insert(hwnd_sibling, SimInstant(5_000_000));

        // 10 ms after hiding WS 1, Windows bounces foreground to a sibling window on WS 1.
        // Must NOT be flagged as explicit_user_click and MUST stay in self_hidden.
        assert!(!classify_foreground_self_hidden(
            &mut self_hidden,
            hwnd_sibling,
            SimInstant(5_010_000),
        ));
        assert!(self_hidden.contains_key(&hwnd_sibling));

        // 4 seconds after hiding WS 2, user Alt+Tabs to Discord on WS 2.
        // Must be flagged as explicit_user_click and removed from self_hidden.
        assert!(classify_foreground_self_hidden(
            &mut self_hidden,
            hwnd_inactive_ws,
            SimInstant(5_010_000),
        ));
        assert!(!self_hidden.contains_key(&hwnd_inactive_ws));

        // Non-hidden window returns false.
        assert!(!classify_foreground_self_hidden(
            &mut self_hidden,
            hwnd_visible,
            SimInstant(5_010_000),
        ));
    }

    #[test]
    fn target_dpi_for_rect_selects_containing_or_nearest_monitor() {
        use aero_platform::CoordSpace;

        let primary = MonitorInfo {
            id: "DISPLAY1".to_owned(),
            name: "DISPLAY1".to_owned(),
            is_primary: true,
            rect: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1040),
            coord_space: CoordSpace::Physical,
            scale_factor: 1.0,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        };
        let hidpi = MonitorInfo {
            id: "DISPLAY2".to_owned(),
            name: "DISPLAY2".to_owned(),
            is_primary: false,
            rect: Rect::new(1920, 0, 3840, 2160),
            work_area: Rect::new(1920, 0, 3840, 2120),
            coord_space: CoordSpace::Physical,
            scale_factor: 1.5,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        };
        let monitors = vec![primary, hidpi];

        assert_eq!(target_dpi_for_rect(Rect::new(100, 100, 800, 600), &[]), 96);
        assert_eq!(
            target_dpi_for_rect(Rect::new(100, 100, 800, 600), &monitors),
            96
        );
        assert_eq!(
            target_dpi_for_rect(Rect::new(2100, 100, 1000, 800), &monitors),
            144
        );
        // Outside all monitor rects: falls back to nearest center (`DISPLAY1`).
        assert_eq!(
            target_dpi_for_rect(Rect::new(-1000, 100, 400, 400), &monitors),
            96
        );
    }

    #[test]
    fn resolve_windows_config_path_and_starter_creation_never_overwrite() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "aerogrid-win-cfg-test-{}-{nanos}",
            std::process::id()
        ));
        assert!(std::fs::create_dir_all(&dir).is_ok());

        let explicit = dir.join("custom.toml");
        assert_eq!(
            resolve_windows_config_path(Some(&explicit), Some(&dir)),
            Some(explicit)
        );
        assert_eq!(resolve_windows_config_path(None, None), None);

        // Neither exists -> defaults to `.aerogrid.toml`.
        let aerogrid = dir.join(".aerogrid.toml");
        assert_eq!(
            resolve_windows_config_path(None, Some(&dir)),
            Some(aerogrid.clone())
        );

        // `.aerospace.toml` exists and `.aerogrid.toml` does not -> picks `.aerospace.toml`.
        let aerospace = dir.join(".aerospace.toml");
        assert!(std::fs::write(&aerospace, "# existing aerospace\n").is_ok());
        assert_eq!(
            resolve_windows_config_path(None, Some(&dir)),
            Some(aerospace)
        );

        // `.aerogrid.toml` created via starter helper, then never overwritten.
        assert!(ensure_starter_config_exists(&aerogrid).is_ok());
        assert_eq!(
            resolve_windows_config_path(None, Some(&dir)),
            Some(aerogrid.clone())
        );
        assert!(std::fs::write(&aerogrid, "# user customized\n").is_ok());
        assert!(ensure_starter_config_exists(&aerogrid).is_ok());
        let contents = std::fs::read_to_string(&aerogrid).unwrap_or_default();
        assert_eq!(contents, "# user customized\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_window_async_invalid_hwnd_and_zero_pid_count() {
        assert_eq!(count_visible_top_level_windows_for_pid(0), 0);

        let (tx, rx) = mpsc::sync_channel::<PlatformEvent>(16);
        let backend = match WindowsBackend::new(tx) {
            Ok(b) => b,
            Err(err) => panic!("WindowsBackend::new failed: {err}"),
        };

        let dead = PlatformWindowHandle(0xDEAD_BEEF);
        backend.close_window_async(CommandToken(201), dead, false);
        backend.close_window_async(CommandToken(202), dead, true);

        let deadline = Duration::from_secs(2);
        let mut seen = Vec::new();
        while seen.len() < 2 {
            match rx.recv_timeout(deadline) {
                Ok(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::CloseDispatched { closed }),
                    ..
                }) => {
                    assert!(!closed, "dead HWND must report closed=false");
                    seen.push(token);
                }
                Ok(_) => {}
                Err(err) => panic!("timed out waiting for CloseDispatched: {err}"),
            }
        }
        assert!(seen.contains(&CommandToken(201)));
        assert!(seen.contains(&CommandToken(202)));

        drop(backend);
    }
}
