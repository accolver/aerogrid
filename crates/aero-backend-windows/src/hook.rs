//! Dedicated `WH_KEYBOARD_LL` hook thread and off-hook mask-key injector (`TDD.md §9.1`).
//!
//! Architecture:
//! - **Thread 1 (`THREAD_PRIORITY_HIGHEST`)**: runs only `SetWindowsHookExW(WH_KEYBOARD_LL, ...)`
//!   and `GetMessageW`. Exclusively owns `Arc<ModeKeymap>` and `WindowsKeyState` so the hook
//!   hot path takes **zero locks** and allocates **zero heap memory**.
//! - **Thread 1b (`THREAD_PRIORITY_HIGHEST`)**: dedicated `0xE8` mask-key injector woken by a
//!   Win32 auto-reset event. Checks mask generation before injecting `SendInput(INPUT_KEYBOARD)`
//!   KeyDown+KeyUp tagged with `AERO_INPUT_TAG`. `SendInput` is **never** called inside
//!   `LowLevelKeyboardProc`.

use std::cell::Cell;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use aero_platform::PlatformEvent;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, GetCurrentThreadId, INFINITE, SetEvent, SetThreadPriority,
    THREAD_PRIORITY_HIGHEST, WaitForSingleObject,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG,
    PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_USER,
};

use crate::keymap::{
    DEFAULT_MASK_KEY_VK, HookDecision, KeyEventInput, ModeKeymap, WindowsKeyState,
    generate_input_tag,
};
use crate::win32_util::now_sim;

const WM_APP_SET_KEYMAP: u32 = WM_APP + 1;
const WM_APP_RESET_INPUT: u32 = WM_APP + 2;
const WM_APP_QUIT: u32 = WM_APP + 3;
const WM_APP_SET_SUPPRESSION: u32 = WM_APP + 4;

/// RAII wrapper around a Win32 auto-reset event handle used to wake Thread 1b with no locks.
#[derive(Debug)]
struct Win32Event {
    handle: isize,
}

// SAFETY: Win32 event handles have no thread affinity for `SetEvent`, `WaitForSingleObject`, or `CloseHandle` and are closed once in `Drop`.
unsafe impl Send for Win32Event {}
// SAFETY: `&Win32Event` only invokes thread-safe kernel operations (`SetEvent` and `WaitForSingleObject`).
unsafe impl Sync for Win32Event {}

impl Win32Event {
    fn new_auto_reset() -> Result<Self, String> {
        // SAFETY: Thread-safe unnamed kernel event creation; returned handle is owned by `Win32Event` and closed in `Drop`; null indicates failure.
        let handle = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if handle.is_null() {
            return Err("CreateEventW failed for mask-key injector".to_owned());
        }
        Ok(Self {
            handle: handle as isize,
        })
    }

    fn signal(&self) {
        if self.handle != 0 {
            let h = self.handle as HANDLE;
            // SAFETY: `self.handle` is a live event handle valid for the lifetime of `self`.
            unsafe {
                let _ = SetEvent(h);
            }
        }
    }

    fn wait_infinite(&self) {
        if self.handle != 0 {
            let h = self.handle as HANDLE;
            // SAFETY: `self.handle` is a live event handle valid until `Drop` (Thread 1b is joined before `Win32Event` drops).
            unsafe {
                let _ = WaitForSingleObject(h, INFINITE);
            }
        }
    }
}

impl Drop for Win32Event {
    fn drop(&mut self) {
        if self.handle != 0 {
            let h = self.handle as HANDLE;
            // SAFETY: `self.handle` is owned by `self` and closed exactly once.
            unsafe {
                let _ = CloseHandle(h);
            }
            self.handle = 0;
        }
    }
}

/// Shared lock-free state between Thread 1 (hook) and Thread 1b (mask-key injector).
#[derive(Debug)]
struct MaskInjectorState {
    wake: Win32Event,
    pending_gen: AtomicU64,
    canceled_gen: AtomicU64,
    mask_vk: AtomicU32,
    input_tag: usize,
    stop: AtomicBool,
}

impl MaskInjectorState {
    fn request_mask(&self, generation: u64) {
        self.pending_gen.store(generation, Ordering::Release);
        self.wake.signal();
    }

    fn cancel_through(&self, generation: u64) {
        self.canceled_gen.fetch_max(generation, Ordering::Release);
    }

    fn stop_and_wake(&self) {
        self.stop.store(true, Ordering::Release);
        self.wake.signal();
    }
}

/// Thread-local copy-out runtime owned exclusively by Thread 1.
///
/// Using `Cell<*mut HookRuntime>` avoids `RefCell` borrow checks across `CallNextHookEx`.
struct HookRuntime {
    hook_handle: HHOOK,
    keymap: Arc<ModeKeymap>,
    key_state: WindowsKeyState,
    injector: Arc<MaskInjectorState>,
    event_tx: SyncSender<PlatformEvent>,
    clock_origin: Instant,
}

thread_local! {
    static ACTIVE_HOOK_RUNTIME: Cell<*mut HookRuntime> = const { Cell::new(ptr::null_mut()) };
}

/// RAII guard ensuring `ACTIVE_HOOK_RUNTIME` is cleared before `HookRuntime` is dropped.
struct ActiveHookGuard;

impl ActiveHookGuard {
    fn install(rt: &mut HookRuntime) -> Self {
        ACTIVE_HOOK_RUNTIME.with(|cell| cell.set(ptr::from_mut(rt)));
        Self
    }
}

impl Drop for ActiveHookGuard {
    fn drop(&mut self) {
        ACTIVE_HOOK_RUNTIME.with(|cell| cell.set(ptr::null_mut()));
    }
}

fn boost_current_thread_priority() {
    // SAFETY: `GetCurrentThread()` returns the calling thread pseudo-handle (never closed) for a best-effort priority boost.
    unsafe {
        let thread = GetCurrentThread();
        let _ = SetThreadPriority(thread, THREAD_PRIORITY_HIGHEST);
    }
}

fn inject_mask_key_tap(vk: u16, input_tag: usize) {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: input_tag,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: input_tag,
                },
            },
        },
    ];

    let cb_size = i32::try_from(std::mem::size_of::<INPUT>()).unwrap_or(0);
    // SAFETY: Runs exclusively on Thread 1b (never in `LowLevelKeyboardProc`); `inputs` is a valid 2-element stack array copied synchronously and tagged with `AERO_INPUT_TAG` so Thread 1 skips it; return count is advisory under UIPI.
    unsafe {
        let _ = SendInput(2, inputs.as_ptr(), cb_size);
    }
}

fn run_injector_thread(state: &MaskInjectorState) {
    boost_current_thread_priority();
    let mut last_sent_gen: u64 = 0;

    loop {
        state.wake.wait_infinite();
        if state.stop.load(Ordering::Acquire) {
            break;
        }

        let pending = state.pending_gen.load(Ordering::Acquire);
        let canceled = state.canceled_gen.load(Ordering::Acquire);
        if pending > last_sent_gen && pending > canceled {
            let vk_raw = state.mask_vk.load(Ordering::Acquire);
            let vk =
                u16::try_from(vk_raw).unwrap_or(u16::try_from(DEFAULT_MASK_KEY_VK).unwrap_or(0xE8));
            inject_mask_key_tap(vk, state.input_tag);
            last_sent_gen = pending;
        }
    }
}

/// Handle managing the dedicated `WH_KEYBOARD_LL` hook thread (Thread 1) and the
/// off-hook `0xE8` mask-key injector thread (Thread 1b).
pub struct KeyboardHookHandle {
    hook_thread_id: u32,
    keymap_tx: Sender<Arc<ModeKeymap>>,
    injector: Arc<MaskInjectorState>,
    hook_thread: Option<JoinHandle<()>>,
    injector_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for KeyboardHookHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyboardHookHandle")
            .field("hook_thread_id", &self.hook_thread_id)
            .finish_non_exhaustive()
    }
}

impl KeyboardHookHandle {
    /// Spawns Thread 1b (mask-key injector) and Thread 1 (`WH_KEYBOARD_LL` message loop)
    /// using `Instant::now()` as the monotonic clock origin.
    pub fn spawn(
        initial_keymap: Arc<ModeKeymap>,
        event_tx: SyncSender<PlatformEvent>,
        mask_key_vk: u32,
    ) -> Result<Self, String> {
        Self::spawn_with_clock_origin(initial_keymap, event_tx, mask_key_vk, Instant::now())
    }

    /// Spawns Thread 1b (mask-key injector) and Thread 1 (`WH_KEYBOARD_LL` message loop)
    /// with an explicit monotonic `clock_origin` for emitted [`PlatformEvent`] timestamps.
    pub fn spawn_with_clock_origin(
        initial_keymap: Arc<ModeKeymap>,
        event_tx: SyncSender<PlatformEvent>,
        mask_key_vk: u32,
        clock_origin: Instant,
    ) -> Result<Self, String> {
        let input_tag = generate_input_tag()
            .map_err(|e| format!("failed to generate CSPRNG input tag: {e}"))?;
        let injector = Arc::new(MaskInjectorState {
            wake: Win32Event::new_auto_reset()?,
            pending_gen: AtomicU64::new(0),
            canceled_gen: AtomicU64::new(0),
            mask_vk: AtomicU32::new(mask_key_vk),
            input_tag,
            stop: AtomicBool::new(false),
        });

        let injector_for_thread = Arc::clone(&injector);
        let injector_thread = thread::Builder::new()
            .name("aero-mask-injector".to_owned())
            .spawn(move || run_injector_thread(&injector_for_thread))
            .map_err(|e| format!("failed to spawn mask-key injector thread: {e}"))?;

        let (keymap_tx, keymap_rx) = mpsc::channel::<Arc<ModeKeymap>>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let injector_for_hook = Arc::clone(&injector);

        let hook_thread = match thread::Builder::new()
            .name("aero-kb-hook".to_owned())
            .spawn(move || {
                run_hook_thread(
                    initial_keymap,
                    &keymap_rx,
                    event_tx,
                    injector_for_hook,
                    input_tag,
                    clock_origin,
                    &ready_tx,
                );
            }) {
            Ok(handle) => handle,
            Err(e) => {
                injector.stop_and_wake();
                let _ = injector_thread.join();
                return Err(format!("failed to spawn keyboard hook thread: {e}"));
            }
        };

        let hook_thread_id = match ready_rx.recv() {
            Ok(Ok(tid)) => tid,
            Ok(Err(err)) => {
                injector.stop_and_wake();
                let _ = hook_thread.join();
                let _ = injector_thread.join();
                return Err(err);
            }
            Err(_) => {
                injector.stop_and_wake();
                let _ = hook_thread.join();
                let _ = injector_thread.join();
                return Err("keyboard hook thread exited before signaling readiness".to_owned());
            }
        };

        Ok(Self {
            hook_thread_id,
            keymap_tx,
            injector,
            hook_thread: Some(hook_thread),
            injector_thread: Some(injector_thread),
        })
    }

    /// Atomically replaces the active `ModeKeymap` on Thread 1 without locking the hook path.
    pub fn set_keymap(&self, keymap: Arc<ModeKeymap>) {
        if self.keymap_tx.send(keymap).is_ok() {
            // SAFETY: Thread-safe asynchronous `PostThreadMessageW` to Thread 1's queue; failure during shutdown is ignored.
            unsafe {
                let _ = PostThreadMessageW(self.hook_thread_id, WM_APP_SET_KEYMAP, 0, 0);
            }
        }
    }

    /// Updates the virtual key code used by Thread 1b for menu-masking (`default = 0xE8`).
    pub fn set_mask_key_vk(&self, vk: u32) {
        self.injector.mask_vk.store(vk, Ordering::Release);
    }

    /// Enables or disables live hotkey suppression on Thread 1 (e.g., for `enable off` / `enable on`).
    pub fn set_suppression_enabled(&self, enabled: bool) {
        // SAFETY: Thread-safe asynchronous message post to Thread 1's initialized message queue.
        unsafe {
            let _ = PostThreadMessageW(
                self.hook_thread_id,
                WM_APP_SET_SUPPRESSION,
                usize::from(enabled),
                0,
            );
        }
    }

    /// Requests Thread 1 to clear transient modifiers, `AltGr`, held/suppressed keys, and
    /// cancel any pending mask injection (e.g., on unlock, desktop switch, or reconnect).
    pub fn reset_transient_input_state(&self) {
        let pending = self.injector.pending_gen.load(Ordering::Acquire);
        self.injector.cancel_through(pending);
        // SAFETY: Thread-safe asynchronous message post to Thread 1.
        unsafe {
            let _ = PostThreadMessageW(self.hook_thread_id, WM_APP_RESET_INPUT, 0, 0);
        }
    }
}

impl Drop for KeyboardHookHandle {
    fn drop(&mut self) {
        // SAFETY: Posts quit messages to Thread 1's message queue; thread-safe.
        unsafe {
            let _ = PostThreadMessageW(self.hook_thread_id, WM_APP_QUIT, 0, 0);
            let _ = PostThreadMessageW(self.hook_thread_id, WM_QUIT, 0, 0);
        }
        self.injector.stop_and_wake();

        if let Some(handle) = self.hook_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.injector_thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_hook_thread(
    initial_keymap: Arc<ModeKeymap>,
    keymap_rx: &Receiver<Arc<ModeKeymap>>,
    event_tx: SyncSender<PlatformEvent>,
    injector: Arc<MaskInjectorState>,
    input_tag: usize,
    clock_origin: Instant,
    ready_tx: &SyncSender<Result<u32, String>>,
) {
    boost_current_thread_priority();

    // SAFETY: Pure thread-safe query returning this thread's Win32 ID.
    let tid = unsafe { GetCurrentThreadId() };

    let mut key_state = WindowsKeyState::new(input_tag);
    key_state.set_suppression_enabled(true);

    let mut runtime = HookRuntime {
        hook_handle: ptr::null_mut(),
        keymap: initial_keymap,
        key_state,
        injector,
        event_tx,
        clock_origin,
    };

    // SAFETY: Installed on Thread 1 (which runs `GetMessageW`) with static `low_level_keyboard_proc` (catches panics, never calls `SendInput`); unhooked before exit; null reports error via `ready_tx`.
    let hook = unsafe {
        SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(low_level_keyboard_proc),
            ptr::null_mut(),
            0,
        )
    };
    if hook.is_null() {
        let _ = ready_tx.send(Err("SetWindowsHookExW(WH_KEYBOARD_LL) failed".to_owned()));
        return;
    }
    runtime.hook_handle = hook;

    let _guard = ActiveHookGuard::install(&mut runtime);

    let mut msg = MSG {
        hwnd: ptr::null_mut(),
        message: 0,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
    };

    // Force Windows to allocate Thread 1's message queue BEFORE signaling readiness so
    // immediate `PostThreadMessageW` calls (e.g., initial `set_active_bindings_async`) never fail.
    // SAFETY: Non-removing queue-creation probe on Thread 1 into valid stack `msg`.
    unsafe {
        let _ = PeekMessageW(&raw mut msg, ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
    }

    let _ = ready_tx.send(Ok(tid));

    loop {
        // SAFETY: Pumps messages for Thread 1 into valid stack `msg`; `<= 0` covers both `WM_QUIT` (0) and error (-1).
        let ret = unsafe { GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }

        match msg.message {
            WM_APP_SET_KEYMAP => {
                while let Ok(new_map) = keymap_rx.try_recv() {
                    runtime.keymap = new_map;
                }
            }
            WM_APP_RESET_INPUT => {
                runtime.key_state.reset_transient_input_state();
                let pending = runtime.injector.pending_gen.load(Ordering::Acquire);
                runtime.injector.cancel_through(pending);
            }
            WM_APP_SET_SUPPRESSION => {
                let enabled = msg.wParam != 0;
                runtime.key_state.set_suppression_enabled(enabled);
                if !enabled {
                    runtime.key_state.reset_transient_input_state();
                    let pending = runtime.injector.pending_gen.load(Ordering::Acquire);
                    runtime.injector.cancel_through(pending);
                }
            }
            WM_APP_QUIT => {
                break;
            }
            _ => {
                // SAFETY: Standard Win32 message dispatch for `msg` returned by `GetMessageW`.
                unsafe {
                    let _ = TranslateMessage(&raw const msg);
                    let _ = DispatchMessageW(&raw const msg);
                }
            }
        }
    }

    // SAFETY: Called on Thread 1 (same thread that installed `hook`); unhooked exactly once before exiting.
    unsafe {
        let _ = UnhookWindowsHookEx(hook);
    }
    runtime.hook_handle = ptr::null_mut();
}

// SAFETY: Win32 `LowLevelKeyboardProc` callback invoked on Thread 1; body is wrapped in `catch_unwind` so panics never unwind across FFI.
unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let rt_ptr = ACTIVE_HOOK_RUNTIME.with(Cell::get);
        let hook_handle = if rt_ptr.is_null() {
            ptr::null_mut()
        } else {
            // SAFETY: Thread 1 exclusively owns `HookRuntime` while `ACTIVE_HOOK_RUNTIME` is non-null; copying `hook_handle` leaks no reference.
            unsafe { (*rt_ptr).hook_handle }
        };

        if n_code != i32::try_from(HC_ACTION).unwrap_or(0) || l_param == 0 || rt_ptr.is_null() {
            // SAFETY: Passes event down the hook chain per Win32 `LowLevelKeyboardProc` contract.
            return unsafe { CallNextHookEx(hook_handle, n_code, w_param, l_param) };
        }

        // SAFETY: Invoked by Windows on Thread 1; when `n_code == HC_ACTION`, Windows guarantees `l_param` points to a valid `KBDLLHOOKSTRUCT` for the callback duration.
        let kb = unsafe { &*(l_param as *const KBDLLHOOKSTRUCT) };

        let msg_id = u32::try_from(w_param).unwrap_or(0);
        let is_key_down = matches!(msg_id, WM_KEYDOWN | WM_SYSKEYDOWN);
        let is_key_up = matches!(msg_id, WM_KEYUP | WM_SYSKEYUP);
        if !is_key_down && !is_key_up {
            // SAFETY: Forward non-key-transition message down the hook chain.
            return unsafe { CallNextHookEx(hook_handle, n_code, w_param, l_param) };
        }

        // SAFETY: `rt_ptr` is valid on Thread 1 and unaliased because `WH_KEYBOARD_LL` is non-reentrant here (no `SendInput` in hook).
        let rt = unsafe { &mut *rt_ptr };

        // Clear-only modifier & AltGr self-healing (~100 ns lock-free reads) on key-down transitions.
        if is_key_down && (rt.key_state.modifiers() != 0 || rt.key_state.altgr_active()) {
            let is_down = |vk: i32| {
                // SAFETY: Lock-free kernel key-state read; safe inside `LowLevelKeyboardProc`.
                unsafe { (GetAsyncKeyState(vk).cast_unsigned() & 0x8000) != 0 }
            };
            let alt_down = is_down(0x12) || (kb.flags & 0x20) != 0; // VK_MENU | LLKHF_ALTDOWN
            rt.key_state.reconcile_modifiers_clear_only(
                is_down(0x10),                  // VK_SHIFT
                is_down(0x11),                  // VK_CONTROL
                alt_down,                       // VK_MENU
                is_down(0x5B) || is_down(0x5C), // VK_LWIN | VK_RWIN
                is_down(0xA5),                  // VK_RMENU
            );
        }

        let event = KeyEventInput {
            vk_code: kb.vkCode,
            scan_code: kb.scanCode,
            extended: (kb.flags & 0x01) != 0, // LLKHF_EXTENDED
            is_key_up,
            is_injected: (kb.flags & 0x10) != 0, // LLKHF_INJECTED
            dw_extra_info: kb.dwExtraInfo,
        };

        let decision = rt.key_state.process_event(event, &rt.keymap);

        match decision {
            HookDecision::PassThrough => {
                // SAFETY: Forward unhandled event down the hook chain.
                unsafe { CallNextHookEx(hook_handle, n_code, w_param, l_param) }
            }
            HookDecision::SwallowRepeat => 1,
            HookDecision::SwallowOrphanKeyUp { mask_generation } => {
                rt.injector.cancel_through(mask_generation);
                1
            }
            HookDecision::Suppress {
                binding_id,
                needs_mask_key,
                mask_generation,
            } => {
                if needs_mask_key {
                    rt.injector.request_mask(mask_generation);
                }
                let _ = rt.event_tx.try_send(PlatformEvent::HotkeyTriggered {
                    binding_id,
                    at: now_sim(rt.clock_origin),
                });
                1
            }
        }
    }));

    // On panic, fail open (pass event through) and never unwind across FFI.
    result.unwrap_or_else(|_| {
        // SAFETY: Null hook handle is permitted by `CallNextHookEx` on Windows Vista+.
        unsafe { CallNextHookEx(ptr::null_mut(), n_code, w_param, l_param) }
    })
}
