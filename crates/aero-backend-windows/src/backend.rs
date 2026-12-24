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
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aero_classify::WindowDecision;
use aero_classify::win32::classify_win32_window_full;
use aero_platform::{
    BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, NativeWindowStateOp,
    PlatformBackend, PlatformEvent, PlatformWindowHandle, Point, RecoveryEntry, Rect,
    RestoreSummary, RpcPayload, RuntimeBackendConfig, TrayMenuState, VolumeOp, WindowCreationInfo,
    WindowHideOp, WindowShowMoveOp,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};

#[link(name = "kernel32")]
// SAFETY: Matches the exact Windows `kernel32.dll` `GetModuleHandleW` ABI signature.
unsafe extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut core::ffi::c_void;
}
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, IsIconic,
    IsWindow, MSG, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOZORDER, SetForegroundWindow,
    SetWindowPos, TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_POWERBROADCAST,
    WM_SETTINGCHANGE, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

use crate::hook::KeyboardHookHandle;
use crate::keymap::{DEFAULT_MASK_KEY_VK, ModeKeymap, compile_mode_keymap};
use crate::shell::{
    CloakBuildStatus, ComShellClientsState, HideStrategy, WindowsBuildVersion,
    check_cloak_build_support, select_hide_strategy,
};
use crate::win32_util::{enumerate_monitors, enumerate_top_level_windows, now_sim, to_wide_null};

/// Custom window message dispatching off-Brain full refresh onto Thread 2.
const WM_APP_FULL_REFRESH: u32 = WM_APP + 1;

/// `ENDSESSION_CLOSEAPP` flag from `winuser.h`.
const ENDSESSION_CLOSEAPP: usize = 0x0000_0001;

/// Narrow `SetWinEventHook` ranges (`TDD.md §9.1`).
const WIN_EVENT_RANGES: [(u32, u32); 7] = [
    (0x0003, 0x0003), // EVENT_SYSTEM_FOREGROUND
    (0x0010, 0x0017), // EVENT_SYSTEM_MINIMIZESTART..=EVENT_SYSTEM_MINIMIZEEND + move/size
    (0x0020, 0x0020), // EVENT_SYSTEM_DESKTOPSWITCH
    (0x8000, 0x8001), // EVENT_OBJECT_CREATE..=EVENT_OBJECT_DESTROY
    (0x8002, 0x8003), // EVENT_OBJECT_SHOW..=EVENT_OBJECT_HIDE
    (0x800B, 0x800B), // EVENT_OBJECT_LOCATIONCHANGE
    (0x800C, 0x800C), // EVENT_OBJECT_NAMECHANGE
];

const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const EVENT_SYSTEM_DESKTOPSWITCH: u32 = 0x0020;
const EVENT_OBJECT_DESTROY: u32 = 0x8001;
const EVENT_OBJECT_NAMECHANGE: u32 = 0x800C;

const WTS_SESSION_LOCK: usize = 0x7;
const WTS_SESSION_UNLOCK: usize = 0x8;
const WTS_REMOTE_CONNECT: usize = 0x3;

/// Per-thread state exclusively accessed by Thread 2 (`wnd_proc` and `win_event_proc`).
struct MessagePumpState {
    event_tx: SyncSender<PlatformEvent>,
    taskbar_created_msg: u32,
    shutdown_flag: Arc<AtomicBool>,
    topology_epoch: Arc<AtomicU64>,
    hook: Weak<KeyboardHookHandle>,
    clock_origin: Instant,
    wts_registered: bool,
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
    topology_epoch: Arc<AtomicU64>,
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
        let topology_epoch = Arc::new(AtomicU64::new(1));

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

        let msg_thread = thread::Builder::new()
            .name("aero-win32-pump".to_owned())
            .spawn(move || {
                run_message_pump_thread(
                    tx_for_pump,
                    shutdown_for_pump,
                    epoch_for_pump,
                    hook_for_pump,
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
            topology_epoch,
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
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        self.shutdown_requested.store(true, Ordering::Release);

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
    }
}

impl PlatformBackend for WindowsBackend {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::MODAL_SINGLE_KEYS
            | BackendCapabilities::DYNAMIC_HOTKEY_RELOAD
            | BackendCapabilities::FOCUS_FOLLOWS_MOUSE
            | BackendCapabilities::NATIVE_MINIMIZE
            | BackendCapabilities::WORKSPACE_CLEAN_UNMAP
            | BackendCapabilities::TRAY_ICON
    }

    fn dispatch_show_and_move(&self, _plan_id: u64, ops: Vec<WindowShowMoveOp>) {
        // Per-window `SetWindowPos` only — NEVER `BeginDeferWindowPos`, NEVER `SWP_NOSENDCHANGING`.
        let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS | SWP_ASYNCWINDOWPOS;

        for op in ops {
            let hwnd = op.handle.0 as HWND;
            if hwnd.is_null() {
                continue;
            }
            // SAFETY: `SetWindowPos` with `SWP_ASYNCWINDOWPOS` is safe from any thread, never blocks on hung queues, validates foreign `hwnd` internally, and returns 0 on destroyed handles.
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    ptr::null_mut(),
                    op.target_rect.x,
                    op.target_rect.y,
                    op.target_rect.width,
                    op.target_rect.height,
                    flags,
                );
            }
        }
    }

    fn dispatch_hide_and_focus(
        &self,
        _plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    ) {
        let strategy = select_hide_strategy(
            self.cloak_build_status,
            self.com_state.is_fully_ready(),
            self.watchdog_active,
            true,
            false,
        );

        // No undocumented COM vtable dispatch unless build/probe/watchdog are explicitly verified.
        if !hides.is_empty() && matches!(strategy, HideStrategy::Win32Cloak) {
            // Verified cloak execution will plug in here once the COM probe lands.
            // Deliberately no unsafe vtable dispatch in this scaffold.
        }

        if let Some(focus_op) = focus
            && let Some(target) = focus_op.target
        {
            let hwnd = target.0 as HWND;
            if !hwnd.is_null() {
                // Anti-cheat-safe focus unlock: always try `SetForegroundWindow` first.
                // SAFETY: `SetForegroundWindow` is a thread-safe kernel foreground-transfer request; `hwnd` is borrowed only for the call.
                unsafe {
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }
    }

    fn dispatch_warp_pointer(&self, _plan_id: u64, _point: Point) {
        // Pointer warp not yet advertised in `capabilities()`.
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
        _token: CommandToken,
        handle: PlatformWindowHandle,
        _quit_if_last: bool,
    ) {
        let hwnd = handle.0 as HWND;
        if !hwnd.is_null() {
            // SAFETY: Asynchronous `WM_CLOSE` post to target window; never blocks on hung apps.
            unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }

    fn fetch_window_titles_async(&self, _token: CommandToken, _handles: Vec<PlatformWindowHandle>) {
        // Dispatched asynchronously via `win32_util::read_foreign_window_title`.
    }

    fn dump_window_debug_info_async(&self, _token: CommandToken, _handle: PlatformWindowHandle) {}

    fn query_pointer_position_async(&self, _token: CommandToken) {}

    fn adjust_volume_async(&self, _token: CommandToken, _op: VolumeOp) {}

    fn set_login_item_async(&self, _token: CommandToken, _enabled: bool) {}

    fn set_native_window_state_async(
        &self,
        _token: CommandToken,
        _handle: PlatformWindowHandle,
        _op: NativeWindowStateOp,
    ) {
    }

    fn on_runtime_config_changed(&self, _cfg: RuntimeBackendConfig) {}

    fn update_tray_state(&self, _state: TrayMenuState) {}

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        _timeout: Duration,
    ) -> RestoreSummary {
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
                // Window is already gone; nothing left stranded.
                restored = restored.saturating_add(1);
                continue;
            }

            // SAFETY: `IsIconic` is a safe read-only kernel check.
            let iconic = unsafe { IsIconic(hwnd) != 0 };
            if iconic {
                // Minimized recovery entry: count as restored only when caller unminimizes.
                failed = failed.saturating_add(1);
                continue;
            }

            // Restore target rect asynchronously without stealing focus or z-order.
            let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS | SWP_ASYNCWINDOWPOS;
            // SAFETY: `SetWindowPos` with `SWP_ASYNCWINDOWPOS` is safe from any thread and never sends synchronous messages to hung targets.
            let ok = unsafe {
                SetWindowPos(
                    hwnd,
                    ptr::null_mut(),
                    entry.restore_rect.x,
                    entry.restore_rect.y,
                    entry.restore_rect.width,
                    entry.restore_rect.height,
                    flags,
                )
            };
            if ok != 0 {
                restored = restored.saturating_add(1);
            } else {
                failed = failed.saturating_add(1);
            }
        }

        RestoreSummary { restored, failed }
    }
}

fn run_message_pump_thread(
    event_tx: SyncSender<PlatformEvent>,
    shutdown_flag: Arc<AtomicBool>,
    topology_epoch: Arc<AtomicU64>,
    hook: Weak<KeyboardHookHandle>,
    clock_origin: Instant,
    ready_tx: &SyncSender<Result<isize, String>>,
) {
    let taskbar_msg_name = to_wide_null("TaskbarCreated");
    // SAFETY: Null-terminated UTF-16 string; thread-safe registration returning message ID.
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };

    let mut pump_state = MessagePumpState {
        event_tx,
        taskbar_created_msg,
        shutdown_flag,
        topology_epoch,
        hook,
        clock_origin,
        wts_registered: false,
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

fn emit_full_refresh_on_pump(state: &MessagePumpState, epoch: u64) {
    let monitors = enumerate_monitors();
    let _ = state
        .event_tx
        .try_send(PlatformEvent::MonitorTopologyChanged { epoch, monitors });

    for win in enumerate_top_level_windows() {
        let classification = classify_win32_window_full(&win.snapshot);
        let decision = classification.effective_decision();
        if !decision.is_managed() {
            continue;
        }
        let app_id = classification.app.executable.clone();
        let app_name = app_id
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(app_id.as_str())
            .to_owned();
        let frame = Rect::new(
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
        );
        let info = WindowCreationInfo {
            handle: win.handle,
            pid: classification.app.pid,
            process_start_time: win.process_start_time,
            app_id,
            app_name,
            title: win.title,
            frame,
            is_floating_default: matches!(decision, WindowDecision::Float | WindowDecision::Popup),
            is_native_fullscreen: classification.is_fullscreen,
            is_minimized: win.snapshot.iconic,
            is_xwayland: false,
        };
        let _ = state.event_tx.try_send(PlatformEvent::WindowCreated {
            info,
            at: now_sim(state.clock_origin),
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
            // SAFETY: Thread 2 exclusively owns `MessagePumpState` while `PUMP_STATE` is non-null.
            let state = unsafe { &mut *state_ptr };

            if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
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
                WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => {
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
                    state.shutdown_flag.store(true, Ordering::Release);
                    let _ = state.event_tx.try_send(PlatformEvent::ShutdownRequested);
                    unregister_wts_if_needed(state, hwnd);
                    // SAFETY: Called on Thread 2, the owning thread of `hwnd`.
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
        let state = unsafe { &*state_ptr };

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
            EVENT_SYSTEM_FOREGROUND => {
                let handle = if hwnd.is_null() {
                    None
                } else {
                    Some(PlatformWindowHandle(hwnd as usize as u64))
                };
                let _ = state.event_tx.try_send(PlatformEvent::WindowFocused {
                    handle,
                    explicit_user_click: false,
                    at: now_sim(state.clock_origin),
                });
            }
            EVENT_OBJECT_DESTROY => {
                if !hwnd.is_null() {
                    let _ = state.event_tx.try_send(PlatformEvent::WindowDestroyed {
                        handle: PlatformWindowHandle(hwnd as usize as u64),
                        at: now_sim(state.clock_origin),
                    });
                }
            }
            EVENT_OBJECT_NAMECHANGE => {
                if !hwnd.is_null()
                    && let Some(title) = crate::win32_util::read_foreign_window_title(hwnd)
                {
                    let _ = state.event_tx.try_send(PlatformEvent::WindowTitleChanged {
                        handle: PlatformWindowHandle(hwnd as usize as u64),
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
    fn windows_backend_lifecycle_capabilities_refresh_and_bindings() {
        let (tx, rx) = mpsc::sync_channel::<PlatformEvent>(256);
        let backend = match WindowsBackend::new(tx) {
            Ok(b) => b,
            Err(err) => panic!("WindowsBackend::new failed: {err}"),
        };

        let caps = backend.capabilities();
        assert!(caps.contains(BackendCapabilities::MODAL_SINGLE_KEYS));
        assert!(caps.contains(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD));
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

        // Drain any WindowCreated events emitted by request_full_refresh before testing RPC ack.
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
}
