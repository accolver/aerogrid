//! Win32 FFI helper utilities for `aero-backend-windows` (`TDD.md §9`).
//!
//! Every `unsafe` block carries a `// SAFETY:` justification covering thread affinity,
//! handle/pointer validity & ownership, non-reentrancy, and error handling.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::time::Instant;

use aero_classify::win32::{App, Frame, Win32WindowSnapshot};
use aero_platform::{
    CoordSpace, MonitorInfo, PlatformWindowHandle, Point, PointerHit, RecoveryEntry, Rect,
    RestoreSummary, SimInstant,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, FILETIME, GetLastError, HANDLE, HWND,
    LPARAM, LocalFree, POINT, RECT, WAIT_OBJECT_0,
};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_TRANSITIONS_FORCEDISABLED,
    DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromRect, MonitorFromWindow,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcessId, GetProcessTimes, INFINITE, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows_sys::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    GetDpiForSystem, GetDpiForWindow, GetThreadDpiAwarenessContext, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC};
use windows_sys::core::BOOL;

use crate::geometry::{ShadowInsets, auto_hide_taskbar_inset_px, compute_shadow_insets};
pub use crate::shell_com::query_windows_build_version;

/// Converts elapsed monotonic time since `origin` into a saturating [`SimInstant`] in microseconds.
#[must_use]
pub fn now_sim(origin: Instant) -> SimInstant {
    SimInstant(u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX))
}

/// Local `SHELLEXECUTEINFOW` layout (the `windows-sys` definition is gated behind
/// `Win32_System_Registry`, which is not enabled in the workspace `Cargo.toml`).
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
// SAFETY: Matches the exact Windows `shell32.dll` ABI signatures for `ShellExecuteExW`, `SHAppBarMessage`, and `SHQueryUserNotificationState`.
unsafe extern "system" {
    fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> BOOL;
    fn SHAppBarMessage(dw_message: u32, p_data: *mut AppBarData) -> usize;
    fn SHQueryUserNotificationState(pquns: *mut i32) -> i32;
}

/// Local `APPBARDATA` layout matching `shellapi.h` (`SHAppBarMessage`).
#[repr(C)]
#[allow(non_snake_case)]
struct AppBarData {
    cbSize: u32,
    hWnd: HWND,
    uCallbackMessage: u32,
    uEdge: u32,
    rc: RECT,
    lParam: LPARAM,
}

const ABM_GETSTATE: u32 = 0x0000_0004;
const ABM_GETTASKBARPOS: u32 = 0x0000_0005;
const ABS_AUTOHIDE: usize = 0x0000_0001;

/// Screen edge constants from `shellapi.h` (`APPBARDATA.uEdge`).
pub const ABE_LEFT: u32 = 0;
pub const ABE_TOP: u32 = 1;
pub const ABE_RIGHT: u32 = 2;
pub const ABE_BOTTOM: u32 = 3;

/// `QUERY_USER_NOTIFICATION_STATE::QUNS_RUNNING_D3D_FULL_SCREEN` from `shellapi.h`.
pub const QUNS_RUNNING_D3D_FULL_SCREEN: i32 = 3;

use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetCursorPos,
    GetForegroundWindow, GetShellWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    MONITORINFOF_PRIMARY, RealGetWindowClassW, SW_HIDE, SW_MAXIMIZE, SW_RESTORE,
    SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOCOPYBITS, SWP_NOZORDER, SetCursorPos, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindowAsync, WindowFromPoint,
};

/// `SDDL_REVISION_1` constant from `sddl.h`.
const SDDL_REVISION_1: u32 = 1;

/// Single-instance mutex name (`TDD.md §9.1`).
pub const SINGLE_INSTANCE_MUTEX_NAME: &str = r"Local\AeroGridDaemon-SingleInstance";

/// Mandatory label SDDL granting Medium-IL no-write access (`TDD.md §9.1, §9.4`).
const MEDIUM_IL_NO_WRITE_SDDL: &str = "S:(ML;;NW;;;ME)";

#[link(name = "kernel32")]
// SAFETY: Standard Win32 `kernel32.dll` symbol for attaching a GUI-subsystem binary to an existing parent console (`ATTACH_PARENT_PROCESS = -1`).
unsafe extern "system" {
    fn AttachConsole(dw_process_id: u32) -> i32;
}

/// Attaches a `windows_subsystem = "windows"` daemon binary to its parent console (if launched
/// from PowerShell/cmd) so `--help`/`--version`/stderr remain visible, while remaining a silent
/// no-op when launched from Explorer, Start Menu, or Windows Startup.
pub fn attach_parent_console_if_present() {
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: Standard Win32 process-console attachment; harmless no-op returning 0 when no parent console exists.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Encodes a UTF-8 Rust string slice as a null-terminated UTF-16 vector.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    wide
}

/// Encodes an [`OsStr`] as a null-terminated UTF-16 vector.
pub fn os_str_to_wide_null(s: &OsStr) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_wide().collect();
    wide.push(0);
    wide
}

/// Outcome of attempting to acquire [`SingleInstanceMutex`].
#[derive(Debug)]
pub enum SingleInstanceOutcome {
    /// This process is the sole owner of the mutex until dropped.
    Acquired(SingleInstanceMutex),
    /// Another daemon instance already owns the mutex.
    AlreadyExists,
}

/// RAII owner of `Local\AeroGridDaemon-SingleInstance` with `S:(ML;;NW;;;ME)` and
/// `bInheritHandle = FALSE`.
#[derive(Debug)]
pub struct SingleInstanceMutex {
    handle: isize,
}

// SAFETY: A Win32 mutex created with `bInitialOwner = FALSE` has no thread affinity for ownership or `CloseHandle` and is closed once in `Drop`.
unsafe impl Send for SingleInstanceMutex {}
// SAFETY: `&SingleInstanceMutex` provides no interior mutability or handle mutation.
unsafe impl Sync for SingleInstanceMutex {}

impl SingleInstanceMutex {
    /// Acquires `Local\AeroGridDaemon-SingleInstance`.
    ///
    /// Returns [`SingleInstanceOutcome::AlreadyExists`] if another instance already holds it.
    pub fn acquire() -> Result<SingleInstanceOutcome, String> {
        Self::acquire_named(SINGLE_INSTANCE_MUTEX_NAME)
    }

    /// Acquires a named single-instance mutex with `S:(ML;;NW;;;ME)` and `bInheritHandle = FALSE`.
    ///
    /// Returns [`SingleInstanceOutcome::AlreadyExists`] if another owner already holds `mutex_name`.
    pub fn acquire_named(mutex_name: &str) -> Result<SingleInstanceOutcome, String> {
        let sddl = to_wide_null(MEDIUM_IL_NO_WRITE_SDDL);
        let name = to_wide_null(mutex_name);
        let mut psd: PSECURITY_DESCRIPTOR = ptr::null_mut();

        // SAFETY: Thread-safe SDDL conversion; `sddl` is null-terminated UTF-16, `psd` is a valid out-param freed with `LocalFree` below, and 0 returns `GetLastError()`.
        let sd_ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut psd,
                ptr::null_mut(),
            )
        };
        if sd_ok == 0 {
            // SAFETY: No special thread affinity; reads this thread's last Win32 error.
            let err = unsafe { GetLastError() };
            return Err(format!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {err}"
            ));
        }

        let sa = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: psd,
            bInheritHandle: 0, // FALSE: never inherit daemon mutex into child processes.
        };

        // SAFETY: Thread-safe mutex creation; `sa` points to `psd` valid until `LocalFree`, `name` is null-terminated UTF-16, returned handle is closed on `AlreadyExists` or `Drop`, and null returns `GetLastError()`.
        let handle = unsafe { CreateMutexW(&raw const sa, 0, name.as_ptr()) };
        // SAFETY: `GetLastError()` must be captured before `LocalFree` can overwrite it.
        let last_err = unsafe { GetLastError() };

        // SAFETY: `psd` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW` and is no longer referenced after `CreateMutexW` returns.
        unsafe {
            let _ = LocalFree(psd);
        }

        if handle.is_null() {
            return Err(format!("CreateMutexW failed: {last_err}"));
        }

        if last_err == ERROR_ALREADY_EXISTS {
            // SAFETY: `handle` is a valid non-null handle we own; no other reference exists.
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(SingleInstanceOutcome::AlreadyExists);
        }

        Ok(SingleInstanceOutcome::Acquired(Self {
            handle: handle as isize,
        }))
    }
}

impl Drop for SingleInstanceMutex {
    fn drop(&mut self) {
        if self.handle != 0 {
            let h = self.handle as HANDLE;
            // SAFETY: `self.handle` was returned by `CreateMutexW`, is non-zero, and is closed once before being cleared to 0.
            unsafe {
                let _ = CloseHandle(h);
            }
            self.handle = 0;
        }
    }
}

/// UIPI-safe, zero-IPC foreign-window title reader (`TDD.md §9.1`).
///
/// Reads the `win32k` kernel cache via `GetWindowTextW`, strictly guarded by
/// `pid != GetCurrentProcessId()` so it never sends synchronous `WM_GETTEXT` to our own
/// threads or stalls on hung external windows.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn read_foreign_window_title(hwnd: HWND) -> Option<String> {
    if hwnd.is_null() {
        return None;
    }

    let mut pid: u32 = 0;
    // SAFETY: `GetWindowThreadProcessId` is a thread-safe kernel metadata lookup borrowing `hwnd`; `pid` is a valid stack `u32` (0 indicates invalid handle).
    let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    // SAFETY: Pure thread-safe process ID lookup.
    let self_pid = unsafe { GetCurrentProcessId() };
    if pid == 0 || pid == self_pid {
        return None;
    }

    let mut buf = [0u16; 512];
    let max_count = i32::try_from(buf.len()).unwrap_or(512);
    // SAFETY: Guarded by `pid != self_pid` so `GetWindowTextW` reads the kernel cache without cross-thread `WM_GETTEXT`; `buf` holds `max_count` UTF-16 units; 0 means empty or error.
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), max_count) };
    if len <= 0 {
        return None;
    }
    let slice_len = usize::try_from(len).ok()?.min(buf.len());
    Some(String::from_utf16_lossy(&buf[..slice_len]))
}

/// Ensures `PerMonitorV2` DPI awareness for the current process and thread (`TDD.md §9.3`).
///
/// Accepts `ERROR_ACCESS_DENIED` when the manifest or an earlier call already locked the
/// process DPI awareness context, and verifies the effective context matches
/// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
pub fn ensure_per_monitor_v2_dpi() -> Result<(), String> {
    // SAFETY: Configures process DPI awareness using the OS sentinel constant; returns 0 if already locked (`ERROR_ACCESS_DENIED`) or unsupported.
    let ok = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if ok == 0 {
        // SAFETY: Reads last error set on this thread by `SetProcessDpiAwarenessContext`.
        let err = unsafe { GetLastError() };
        if err != ERROR_ACCESS_DENIED {
            return Err(format!("SetProcessDpiAwarenessContext failed: {err}"));
        }
    }

    // SAFETY: Read-only query returning the calling thread's active DPI awareness context sentinel.
    let current = unsafe { GetThreadDpiAwarenessContext() };
    // SAFETY: Compares two Win32 DPI awareness context handles/sentinels.
    let equal = unsafe {
        AreDpiAwarenessContextsEqual(current, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    };
    if equal == 0 {
        return Err("active thread DPI awareness context is not PER_MONITOR_AWARE_V2".to_owned());
    }
    Ok(())
}

/// Launches the watchdog helper via `ShellExecuteExW` (`TDD.md §9.1`, `AGENTS.md §4`).
///
/// Never uses `CreateProcessW` for `uiAccess="true"` self-re-exec (which fails with error 740).
pub fn launch_watchdog_shellexecute(exe_path: &Path, args: &str) -> Result<(), String> {
    let file_wide = os_str_to_wide_null(exe_path.as_os_str());
    let params_wide = to_wide_null(args);

    let mut info = ShellExecuteInfoW {
        cbSize: u32::try_from(std::mem::size_of::<ShellExecuteInfoW>()).unwrap_or(0),
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: ptr::null_mut(),
        lpVerb: ptr::null(),
        lpFile: file_wide.as_ptr(),
        lpParameters: params_wide.as_ptr(),
        lpDirectory: ptr::null(),
        nShow: SW_HIDE,
        hInstApp: ptr::null_mut(),
        lpIDList: ptr::null_mut(),
        lpClass: ptr::null(),
        hkeyClass: ptr::null_mut(),
        dwHotKey: 0,
        hIconOrMonitor: ptr::null_mut(),
        hProcess: ptr::null_mut(),
    };

    // SAFETY: `SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI` runs synchronously with no UI; UTF-16 buffers outlive call; `cbSize` matches struct; `SEE_MASK_NOCLOSEPROCESS` is unset so we do not own `hProcess`; 0 sets `GetLastError()`.
    let ok = unsafe { ShellExecuteExW(&raw mut info) };
    if ok == 0 {
        // SAFETY: Reads last error set on this thread by `ShellExecuteExW`.
        let err = unsafe { GetLastError() };
        return Err(format!("ShellExecuteExW watchdog launch failed: {err}"));
    }
    Ok(())
}

#[link(name = "kernel32")]
// SAFETY: Standard Win32 `kernel32.dll` symbol returning milliseconds elapsed since system boot.
unsafe extern "system" {
    fn GetTickCount64() -> u64;
}

/// Computes a stable per-boot identifier on Windows from `SystemTime::now() - GetTickCount64()`,
/// rounded to a 60-second bucket so minor NTP jitter within a boot never flips the ID while a
/// reboot always produces a distinct bucket.
#[must_use]
pub fn windows_boot_id() -> String {
    // SAFETY: (a) Thread-safe lock-free kernel read. (b) No pointers. (c) Non-reentrant. (d) Always succeeds.
    let uptime_ms = unsafe { GetTickCount64() };
    let Ok(now_since_epoch) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
    else {
        return "os-boot-unknown".to_owned();
    };
    let boot_epoch_secs = now_since_epoch.as_secs().saturating_sub(uptime_ms / 1_000);
    let bucket = boot_epoch_secs / 60;
    format!("win-boot-{bucket}")
}

/// Queries the creation time of `pid` as a raw 64-bit Windows `FILETIME` value.
pub fn query_process_start_time(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }

    // SAFETY: Thread-safe kernel call with minimal `PROCESS_QUERY_LIMITED_INFORMATION` right; returned handle is closed before returning; null indicates gone or denied.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }

    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;

    // SAFETY: All four `FILETIME` out-parameters are valid stack structs and `handle` is valid and closed immediately afterwards; 0 indicates failure.
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };

    // SAFETY: `handle` was returned by `OpenProcess` above and is closed exactly once here.
    unsafe {
        let _ = CloseHandle(handle);
    }

    if ok == 0 {
        return None;
    }

    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

struct EnumMonitorsContext {
    auto_hide_taskbars: Vec<(u32, HMONITOR)>,
    monitors: Vec<MonitorInfo>,
}

/// Shrinks the given `edge` (`ABE_LEFT`..`ABE_BOTTOM`) of `work_area` so it leaves at least
/// `inset_px` physical pixels clear along the matching edge of `monitor_rect`.
///
/// If `work_area` is already inset by at least `inset_px` along that edge (e.g., a visible
/// taskbar or top bar), `work_area` is returned unchanged. Unknown edges and non-positive
/// `inset_px` are no-ops.
#[must_use]
pub fn shrink_work_area_for_auto_hide(
    work_area: Rect,
    monitor_rect: Rect,
    edge: u32,
    inset_px: i32,
) -> Rect {
    if inset_px <= 0 {
        return work_area;
    }

    let inset = i64::from(inset_px);
    let mut wa_left = i64::from(work_area.x);
    let mut wa_top = i64::from(work_area.y);
    let mut wa_right = wa_left + i64::from(work_area.width);
    let mut wa_bottom = wa_top + i64::from(work_area.height);

    let mon_left = i64::from(monitor_rect.x);
    let mon_top = i64::from(monitor_rect.y);
    let mon_right = mon_left + i64::from(monitor_rect.width);
    let mon_bottom = mon_top + i64::from(monitor_rect.height);

    match edge {
        ABE_LEFT => {
            let target = mon_left + inset;
            if wa_left < target {
                wa_left = target.min(wa_right);
            }
        }
        ABE_TOP => {
            let target = mon_top + inset;
            if wa_top < target {
                wa_top = target.min(wa_bottom);
            }
        }
        ABE_RIGHT => {
            let target = mon_right - inset;
            if wa_right > target {
                wa_right = target.max(wa_left);
            }
        }
        ABE_BOTTOM => {
            let target = mon_bottom - inset;
            if wa_bottom > target {
                wa_bottom = target.max(wa_top);
            }
        }
        _ => return work_area,
    }

    let clamp_i32 = |v: i64| i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX });
    Rect::new(
        clamp_i32(wa_left),
        clamp_i32(wa_top),
        clamp_i32((wa_right - wa_left).max(0)),
        clamp_i32((wa_bottom - wa_top).max(0)),
    )
}

#[link(name = "user32")]
// SAFETY: Matches exact Windows `user32.dll` `FindWindowExW` ABI signature for enumerating `Shell_SecondaryTrayWnd`.
unsafe extern "system" {
    fn FindWindowExW(
        hwnd_parent: HWND,
        hwnd_child_after: HWND,
        lpsz_class: *const u16,
        lpsz_window: *const u16,
    ) -> HWND;
}

fn infer_taskbar_edge(tb_rect: Rect, mon_rect: Rect) -> u32 {
    if tb_rect.width >= tb_rect.height {
        let tb_cy = i64::from(tb_rect.y) + i64::from(tb_rect.height) / 2;
        let mon_cy = i64::from(mon_rect.y) + i64::from(mon_rect.height) / 2;
        if tb_cy < mon_cy { ABE_TOP } else { ABE_BOTTOM }
    } else {
        let tb_cx = i64::from(tb_rect.x) + i64::from(tb_rect.width) / 2;
        let mon_cx = i64::from(mon_rect.x) + i64::from(mon_rect.width) / 2;
        if tb_cx < mon_cx { ABE_LEFT } else { ABE_RIGHT }
    }
}

/// Queries whether the Windows taskbar is in auto-hide mode and returns `(edge, hmonitor)` entries
/// for the primary taskbar and any secondary-monitor `Shell_SecondaryTrayWnd` taskbars.
fn query_auto_hide_taskbars() -> Vec<(u32, HMONITOR)> {
    let cb_size = u32::try_from(std::mem::size_of::<AppBarData>()).unwrap_or(0);
    let mut abd = AppBarData {
        cbSize: cb_size,
        hWnd: ptr::null_mut(),
        uCallbackMessage: 0,
        uEdge: 0,
        rc: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        lParam: 0,
    };

    // SAFETY: (a) `SHAppBarMessage` is safe from any thread with no COM affinity.
    // (b) `abd` is a valid stack `APPBARDATA` with `cbSize` initialized.
    // (c) Shell IPC query; does not re-enter our callbacks.
    // (d) Returns state bitmask; only `ABS_AUTOHIDE` triggers the lookups below.
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &raw mut abd) };
    if (state & ABS_AUTOHIDE) == 0 {
        return Vec::new();
    }

    let mut entries = Vec::new();

    abd.cbSize = cb_size;
    // SAFETY: (a) Safe from any thread.
    // (b) `abd` is a valid stack `APPBARDATA` with `cbSize` initialized.
    // (c) Shell IPC query; non-reentrant.
    // (d) Returns 0 on failure; checked before reading `uEdge`/`rc`.
    let ok = unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &raw mut abd) };
    if ok != 0 {
        // SAFETY: (a) Read-only GDI monitor lookup safe on any thread.
        // (b) `abd.rc` is a valid stack `RECT` populated by `ABM_GETTASKBARPOS`.
        // (c) Kernel read; non-reentrant.
        // (d) Checked for null before pushing.
        let hmon = unsafe { MonitorFromRect(&raw const abd.rc, MONITOR_DEFAULTTONEAREST) };
        if !hmon.is_null() {
            entries.push((abd.uEdge, hmon));
        }
    }

    // Also include secondary-monitor auto-hide taskbars (`Shell_SecondaryTrayWnd`).
    let secondary_class = to_wide_null("Shell_SecondaryTrayWnd");
    let mut after: HWND = ptr::null_mut();
    for _ in 0..16 {
        // SAFETY: (a) Thread-safe window-class enumeration. (b) `secondary_class` is null-terminated UTF-16. (c) Non-reentrant. (d) Returns null when no more matches.
        let tb_hwnd = unsafe {
            FindWindowExW(
                ptr::null_mut(),
                after,
                secondary_class.as_ptr(),
                ptr::null(),
            )
        };
        if tb_hwnd.is_null() {
            break;
        }
        after = tb_hwnd;
        let mut tb_rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: (a) Thread-safe bounds read. (b) `tb_rc` is valid stack out-param. (c) Non-reentrant. (d) Returns 0 on failure.
        if unsafe { GetWindowRect(tb_hwnd, &raw mut tb_rc) } == 0 {
            continue;
        }
        // SAFETY: (a) Read-only GDI monitor lookup. (b) `tb_hwnd` validated above. (c) Non-reentrant. (d) Null skipped.
        let hmon = unsafe { MonitorFromWindow(tb_hwnd, MONITOR_DEFAULTTONEAREST) };
        if hmon.is_null() || entries.iter().any(|&(_, m)| m == hmon) {
            continue;
        }
        let mut mi = MONITORINFO {
            cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0),
            rcMonitor: tb_rc,
            rcWork: tb_rc,
            dwFlags: 0,
        };
        // SAFETY: (a) Read-only GDI query. (b) `mi.cbSize` initialized. (c) Non-reentrant. (d) Returns 0 on failure.
        if unsafe { GetMonitorInfoW(hmon, &raw mut mi) } != 0 {
            let edge = infer_taskbar_edge(rect_from_win32(tb_rc), rect_from_win32(mi.rcMonitor));
            entries.push((edge, hmon));
        }
    }

    entries
}

/// Enumerates active display monitors in `CoordSpace::Physical` with `scale_factor = dpi / 96.0`,
/// reserving `ceil(2.0 * scale_factor)` px along an auto-hidden taskbar edge (`TDD.md §9.3`).
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut ctx = EnumMonitorsContext {
        auto_hide_taskbars: query_auto_hide_taskbars(),
        monitors: Vec::new(),
    };
    let user_data = (&raw mut ctx) as LPARAM;

    // SAFETY: (a) Synchronous single-threaded enumeration on the calling thread.
    // (b) `ctx` lives for the entire `EnumDisplayMonitors` call; `enum_monitor_proc` retains no pointers or OS handles.
    // (c) `enum_monitor_proc` catches all panics and does not re-enter `EnumDisplayMonitors`.
    // (d) Partial/empty enumeration returns `ctx.monitors` cleanly without panicking.
    let _ok = unsafe {
        EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(enum_monitor_proc),
            user_data,
        )
    };

    ctx.monitors
}

const fn rect_from_win32(r: RECT) -> Rect {
    Rect::new(
        r.left,
        r.top,
        r.right.saturating_sub(r.left),
        r.bottom.saturating_sub(r.top),
    )
}

// SAFETY: Win32 `MONITORENUMPROC` callback invoked synchronously inside `enumerate_monitors`; body is wrapped in `catch_unwind` so panics never unwind across FFI.
unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data == 0 || hmonitor.is_null() {
            return 1;
        }

        // SAFETY: (a) Synchronous callback on `enumerate_monitors`'s calling thread.
        // (b) `data` points to the live `EnumMonitorsContext` on `enumerate_monitors`'s stack.
        // (c) `GetMonitorInfoW`/`GetDpiForMonitor` do not re-enter `EnumDisplayMonitors`.
        // (d) Null checks above prevent invalid dereferences.
        let ctx = unsafe { &mut *(data as *mut EnumMonitorsContext) };

        let mut mi = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: u32::try_from(std::mem::size_of::<MONITORINFOEXW>()).unwrap_or(0),
                rcMonitor: RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                rcWork: RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                dwFlags: 0,
            },
            szDevice: [0u16; 32],
        };

        // SAFETY: `mi.monitorInfo.cbSize` is initialized to `size_of::<MONITORINFOEXW>()` as required by `GetMonitorInfoW`.
        let ok = unsafe { GetMonitorInfoW(hmonitor, (&raw mut mi).cast::<MONITORINFO>()) };
        if ok == 0 {
            return 1;
        }

        let mut dpi_x: u32 = 0;
        let mut dpi_y: u32 = 0;
        // SAFETY: `hmonitor` is valid for the callback lifetime; out-params are valid stack `u32`s.
        let dpi_hr = unsafe {
            GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y)
        };
        let effective_dpi = if dpi_hr == 0 && dpi_x > 0 {
            dpi_x
        } else {
            // SAFETY: Thread-safe fallback returning system DPI.
            let sys = unsafe { GetDpiForSystem() };
            if sys > 0 { sys } else { 96 }
        };
        let scale_factor = f64::from(effective_dpi) / 96.0;

        let nul_pos = mi
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(mi.szDevice.len());
        let name = String::from_utf16_lossy(&mi.szDevice[..nul_pos]);
        let id = if name.is_empty() {
            format!("monitor-{}", ctx.monitors.len())
        } else {
            name.clone()
        };

        let monitor_rect = rect_from_win32(mi.monitorInfo.rcMonitor);
        let mut work_area = rect_from_win32(mi.monitorInfo.rcWork);
        if let Some(&(edge, _)) = ctx
            .auto_hide_taskbars
            .iter()
            .find(|&&(_, tb_hmon)| tb_hmon == hmonitor)
        {
            let inset_px = auto_hide_taskbar_inset_px(scale_factor);
            work_area = shrink_work_area_for_auto_hide(work_area, monitor_rect, edge, inset_px);
        }

        ctx.monitors.push(MonitorInfo {
            id,
            name,
            is_primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            rect: monitor_rect,
            work_area,
            coord_space: CoordSpace::Physical,
            scale_factor,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        });

        1 // Continue enumeration.
    }));

    // Return 0 on panic to stop enumeration cleanly without unwinding across FFI.
    result.unwrap_or(0)
}

/// Owned snapshot of a top-level Win32 window gathered via `EnumWindows`.
#[derive(Debug, Clone)]
pub struct EnumeratedWin32Window {
    pub handle: PlatformWindowHandle,
    pub process_start_time: u64,
    pub title: String,
    pub snapshot: Win32WindowSnapshot,
}

struct EnumWindowsContext {
    foreground: HWND,
    quns: i32,
    windows: Vec<EnumeratedWin32Window>,
}

/// Queries the current shell user notification state (`SHQueryUserNotificationState`).
pub fn query_user_notification_state() -> Option<i32> {
    let mut quns: i32 = 0;
    // SAFETY: (a) Thread-safe `shell32.dll` query with no COM/UI affinity.
    // (b) `quns` is a valid stack `i32` out-parameter.
    // (c) Shell read query; non-reentrant.
    // (d) Returns `HRESULT` (`0` = `S_OK`); non-zero returns `None`.
    let hr = unsafe { SHQueryUserNotificationState(&raw mut quns) };
    if hr == 0 { Some(quns) } else { None }
}

/// Determines whether a window qualifies as exclusive D3D fullscreen per `TDD.md §9.2` Stage 4.
///
/// Requires `QUNS_RUNNING_D3D_FULL_SCREEN`, foreground focus, non-spanning window, and an
/// available usable monitor frame covered exactly or exceeded (zero tolerance) with widened
/// `i64` arithmetic.
#[must_use]
pub fn is_d3d_fullscreen_window(
    quns: i32,
    is_foreground: bool,
    window_frame: Frame,
    monitor_frame: Option<Frame>,
    spans_monitors: bool,
) -> bool {
    if quns != QUNS_RUNNING_D3D_FULL_SCREEN || !is_foreground || spans_monitors {
        return false;
    }
    let Some(monitor) = monitor_frame else {
        return false;
    };
    let monitor_usable = monitor.right.saturating_sub(monitor.left) > 1
        && monitor.bottom.saturating_sub(monitor.top) > 1;
    monitor_usable
        && i64::from(window_frame.left) <= i64::from(monitor.left)
        && i64::from(window_frame.top) <= i64::from(monitor.top)
        && i64::from(window_frame.right) >= i64::from(monitor.right)
        && i64::from(window_frame.bottom) >= i64::from(monitor.bottom)
}

/// Queries the executable image path and creation `FILETIME` for `pid` using
/// `PROCESS_QUERY_LIMITED_INFORMATION`.
fn query_process_identity(pid: u32) -> (String, u64) {
    if pid == 0 {
        return (String::new(), 0);
    }

    // SAFETY: Thread-safe kernel call with minimal `PROCESS_QUERY_LIMITED_INFORMATION` right; handle is closed below; null indicates gone or denied.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return (String::new(), 0);
    }

    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;
    // SAFETY: All four `FILETIME` out-parameters are valid stack structs and `handle` is live; 0 indicates failure.
    let times_ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    let start_time = if times_ok != 0 {
        (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime)
    } else {
        0
    };

    let mut path_buf = [0u16; 512];
    let mut path_len = u32::try_from(path_buf.len()).unwrap_or(512);
    let path_ptr = path_buf.as_mut_ptr();
    // SAFETY: `path_ptr` points to `path_buf` with capacity `path_len` UTF-16 units and `handle` is live; 0 indicates failure or truncation.
    let name_ok = unsafe { QueryFullProcessImageNameW(handle, 0, path_ptr, &raw mut path_len) };
    let executable = if name_ok != 0 {
        let len = usize::try_from(path_len).unwrap_or(0).min(path_buf.len());
        String::from_utf16_lossy(&path_buf[..len])
    } else {
        String::new()
    };

    // SAFETY: `handle` was returned by `OpenProcess` above and is closed exactly once here.
    unsafe {
        let _ = CloseHandle(handle);
    }

    (executable, start_time)
}

/// Enumerates top-level Win32 windows via `EnumWindows` and populates
/// [`aero_classify::win32::Win32WindowSnapshot`] values for classification.
pub fn enumerate_top_level_windows() -> Vec<EnumeratedWin32Window> {
    // SAFETY: Pure read-only Win32 query returning the current foreground window handle (or null).
    let foreground = unsafe { GetForegroundWindow() };
    let quns = query_user_notification_state().unwrap_or(0);
    let mut ctx = EnumWindowsContext {
        foreground,
        quns,
        windows: Vec::new(),
    };
    let user_data = (&raw mut ctx) as LPARAM;

    // SAFETY: `ctx` lives for the synchronous `EnumWindows` call; `enum_window_proc` catches all panics and retains no OS handles.
    let _ok = unsafe { EnumWindows(Some(enum_window_proc), user_data) };

    ctx.windows
}

const fn frame_from_win32(r: RECT) -> Frame {
    Frame {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn query_window_monitor_frame(hwnd: HWND) -> Option<Frame> {
    // SAFETY: Read-only monitor lookup for `hwnd`; null indicates no monitor matched.
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmon.is_null() {
        return None;
    }
    let mut mi = MONITORINFO {
        cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0),
        rcMonitor: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        rcWork: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        dwFlags: 0,
    };
    // SAFETY: `mi.cbSize` is initialized to `size_of::<MONITORINFO>()` for `GetMonitorInfoW`.
    if unsafe { GetMonitorInfoW(hmon, &raw mut mi) } != 0 {
        Some(frame_from_win32(mi.rcMonitor))
    } else {
        None
    }
}

fn query_window_class_name(hwnd: HWND) -> String {
    let mut class_buf = [0u16; 256];
    let class_cap = u32::try_from(class_buf.len()).unwrap_or(256);
    // SAFETY: `class_buf` holds `class_cap` UTF-16 units; `RealGetWindowClassW` returns copied character count or 0.
    let class_len = unsafe { RealGetWindowClassW(hwnd, class_buf.as_mut_ptr(), class_cap) };
    if class_len > 0 {
        let len = usize::try_from(class_len).unwrap_or(0).min(class_buf.len());
        String::from_utf16_lossy(&class_buf[..len])
    } else {
        String::new()
    }
}

fn query_window_cloak_bits(hwnd: HWND) -> u32 {
    let mut cloak_bits: u32 = 0;
    let cloak_size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    // SAFETY: `cloak_bits` is a valid stack `u32` matching `cloak_size`; non-zero HRESULT leaves `cloak_bits` at 0.
    let cloak_hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            u32::try_from(DWMWA_CLOAKED).unwrap_or(14),
            (&raw mut cloak_bits).cast::<core::ffi::c_void>(),
            cloak_size,
        )
    };
    if cloak_hr == 0 { cloak_bits } else { 0 }
}

fn snapshot_window_with_foreground(hwnd: HWND, foreground: HWND) -> Option<EnumeratedWin32Window> {
    let quns = if !foreground.is_null() && hwnd == foreground {
        query_user_notification_state().unwrap_or(0)
    } else {
        0
    };
    snapshot_window_with_quns(hwnd, foreground, quns)
}

fn snapshot_window_with_quns(
    hwnd: HWND,
    foreground: HWND,
    quns: i32,
) -> Option<EnumeratedWin32Window> {
    if hwnd.is_null() {
        return None;
    }

    // SAFETY: Read-only kernel check verifying `hwnd` is still a valid window handle.
    let valid = unsafe { IsWindow(hwnd) != 0 };
    if !valid {
        return None;
    }
    // SAFETY: Read-only kernel check for top-level window visibility.
    let visible = unsafe { IsWindowVisible(hwnd) != 0 };
    // SAFETY: Read-only kernel check for minimized state.
    let iconic = unsafe { IsIconic(hwnd) != 0 };
    // SAFETY: Read-only kernel check for maximized state.
    let zoomed = unsafe { IsZoomed(hwnd) != 0 };

    // SAFETY: Read-only window style query for `hwnd`; 0 on error.
    let style_raw = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    let style = u32::try_from(style_raw.cast_unsigned() & 0xFFFF_FFFF).unwrap_or(0);
    // SAFETY: Read-only extended window style query for `hwnd`; 0 on error.
    let ex_style_raw = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    let ex_style = u32::try_from(ex_style_raw.cast_unsigned() & 0xFFFF_FFFF).unwrap_or(0);

    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `rc` is a valid stack `RECT` out-parameter; `GetWindowRect` returns 0 on failure.
    let rect_ok = unsafe { GetWindowRect(hwnd, &raw mut rc) };
    let frame = if rect_ok != 0 {
        frame_from_win32(rc)
    } else {
        Frame {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        }
    };

    let mut pid: u32 = 0;
    // SAFETY: Thread-safe kernel metadata lookup borrowing `hwnd`; `pid` is a valid stack `u32`.
    let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };

    // SAFETY: Read-only owner query for `hwnd`; returns null when unowned.
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
    let owner_visible = if owner.is_null() {
        None
    } else {
        // SAFETY: `owner` is a non-null `HWND` returned by `GetWindow`; `IsWindowVisible` validates internally.
        Some(unsafe { IsWindowVisible(owner) != 0 })
    };

    let class = query_window_class_name(hwnd);
    let cloak_bits = query_window_cloak_bits(hwnd);
    let monitor = query_window_monitor_frame(hwnd);
    let title = read_foreign_window_title(hwnd).unwrap_or_default();
    let (executable, process_start_time) = query_process_identity(pid);
    let desktop = crate::shell_com::query_window_desktop(hwnd);
    let is_foreground = hwnd == foreground;
    let spans_monitors = false;
    let d3d_fullscreen =
        is_d3d_fullscreen_window(quns, is_foreground, frame, monitor, spans_monitors);

    Some(EnumeratedWin32Window {
        handle: PlatformWindowHandle(hwnd as usize as u64),
        process_start_time,
        title,
        snapshot: Win32WindowSnapshot {
            valid,
            visible,
            iconic,
            zoomed,
            cloak_bits,
            self_hidden: false,
            self_cloaked: false,
            desktop,
            style,
            ex_style,
            owner_visible,
            class,
            host: App { pid, executable },
            hosted_child: None,
            splash: false,
            frame,
            monitor,
            spans_monitors,
            foreground: is_foreground,
            d3d_fullscreen,
        },
    })
}

/// Captures a live [`EnumeratedWin32Window`] snapshot for a single `HWND`.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn snapshot_window(hwnd: HWND) -> Option<EnumeratedWin32Window> {
    if hwnd.is_null() {
        return None;
    }
    // SAFETY: Pure read-only Win32 query returning the current foreground window handle (or null).
    let foreground = unsafe { GetForegroundWindow() };
    snapshot_window_with_foreground(hwnd, foreground)
}

/// Computes guarded DWM shadow insets for `hwnd`, defaulting to zero insets if unavailable.
/// Computes DWM invisible shadow insets for `hwnd`, returning `None` when the window is
/// iconic, zoomed, hidden, cloaked, or has an unavailable extended frame.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn compute_window_shadow_insets_opt(hwnd: HWND) -> Option<ShadowInsets> {
    if hwnd.is_null() {
        return None;
    }

    let mut win_rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `win_rc` is a valid stack `RECT` out-parameter; `GetWindowRect` returns 0 on failure.
    if unsafe { GetWindowRect(hwnd, &raw mut win_rc) } == 0 {
        return None;
    }

    let mut ext_rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let rc_size = u32::try_from(std::mem::size_of::<RECT>()).unwrap_or(16);
    // SAFETY: `ext_rc` is a valid stack `RECT` matching `rc_size`; non-zero HRESULT means unavailable.
    let ext_hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            u32::try_from(DWMWA_EXTENDED_FRAME_BOUNDS).unwrap_or(9),
            (&raw mut ext_rc).cast::<core::ffi::c_void>(),
            rc_size,
        )
    };
    if ext_hr != 0 {
        return None;
    }

    // SAFETY: Read-only kernel check for minimized state.
    let is_iconic = unsafe { IsIconic(hwnd) != 0 };
    // SAFETY: Read-only kernel check for maximized state.
    let is_zoomed = unsafe { IsZoomed(hwnd) != 0 };
    // SAFETY: Read-only kernel check for window visibility.
    let is_visible = unsafe { IsWindowVisible(hwnd) != 0 };
    let cloaked = query_window_cloak_bits(hwnd);

    // SAFETY: Read-only DPI lookup for `hwnd`; returns 0 on invalid handle.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale_factor = if dpi > 0 { f64::from(dpi) / 96.0 } else { 1.0 };

    compute_shadow_insets(
        rect_from_win32(win_rc),
        rect_from_win32(ext_rc),
        is_iconic,
        is_zoomed,
        is_visible,
        cloaked,
        scale_factor,
    )
}

/// Computes DWM invisible shadow insets for `hwnd`, defaulting to zero when unavailable.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn compute_window_shadow_insets(hwnd: HWND) -> ShadowInsets {
    compute_window_shadow_insets_opt(hwnd).unwrap_or_default()
}

/// Returns the visible frame of `hwnd` (`DWMWA_EXTENDED_FRAME_BOUNDS` when available, else `GetWindowRect`).
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn visible_window_rect(hwnd: HWND) -> Option<Rect> {
    if hwnd.is_null() {
        return None;
    }

    let mut ext_rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let rc_size = u32::try_from(std::mem::size_of::<RECT>()).unwrap_or(16);
    // SAFETY: `ext_rc` is a valid stack `RECT` matching `rc_size`; 0 HRESULT indicates success.
    let ext_hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            u32::try_from(DWMWA_EXTENDED_FRAME_BOUNDS).unwrap_or(9),
            (&raw mut ext_rc).cast::<core::ffi::c_void>(),
            rc_size,
        )
    };
    if ext_hr == 0 {
        return Some(rect_from_win32(ext_rc));
    }

    let mut win_rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `win_rc` is a valid stack `RECT` out-parameter; non-zero indicates success.
    if unsafe { GetWindowRect(hwnd, &raw mut win_rc) } != 0 {
        Some(rect_from_win32(win_rc))
    } else {
        None
    }
}

/// Expands a visible target `Rect` outward by `insets` to obtain the outer `SetWindowPos` rect.
#[must_use]
pub const fn expand_rect_for_shadow(target: Rect, insets: ShadowInsets) -> Rect {
    Rect {
        x: target.x.saturating_sub(insets.left),
        y: target.y.saturating_sub(insets.top),
        width: target
            .width
            .saturating_add(insets.left)
            .saturating_add(insets.right),
        height: target
            .height
            .saturating_add(insets.top)
            .saturating_add(insets.bottom),
    }
}

/// Returns the current global cursor position in physical screen coordinates.
pub fn get_cursor_position() -> Option<Point> {
    let mut pt = POINT { x: 0, y: 0 };
    // SAFETY: `pt` is a valid stack `POINT` out-parameter; non-zero indicates success.
    if unsafe { GetCursorPos(&raw mut pt) } != 0 {
        Some(Point::new(pt.x, pt.y))
    } else {
        None
    }
}

/// Moves the global OS cursor to `point` in physical screen coordinates (`SetCursorPos`).
pub fn set_cursor_position(point: Point) -> bool {
    // SAFETY: Thread-safe Win32 cursor warp taking screen coordinates; returns 0 on error or locked desktop.
    unsafe { SetCursorPos(point.x, point.y) != 0 }
}

/// Hit-tests the top-level window under `point` via `WindowFromPoint` + `GetAncestor(GA_ROOT)`.
#[must_use]
pub fn hit_test_window_at(point: Point) -> PointerHit {
    let pt = POINT {
        x: point.x,
        y: point.y,
    };
    // SAFETY: Read-only Win32 point hit-test returning the child/top-level `HWND` at `pt` (or null).
    let hwnd = unsafe { WindowFromPoint(pt) };
    if hwnd.is_null() {
        return PointerHit::NonWindowUi;
    }
    // SAFETY: Read-only Win32 ancestor lookup resolving the top-level root window for `hwnd`.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    // SAFETY: Read-only kernel check verifying `root` is a valid window handle.
    if !root.is_null() && unsafe { IsWindow(root) != 0 } {
        PointerHit::OsWindow(PlatformWindowHandle(root as usize as u64))
    } else {
        PointerHit::NonWindowUi
    }
}

/// Blocks with zero polling until `parent_pid` exits via `WaitForSingleObject(INFINITE)`.
///
/// Returns `Ok(())` immediately if `parent_pid` has already exited (`ERROR_INVALID_PARAMETER`),
/// and returns `Err(...)` for `ERROR_ACCESS_DENIED` or other Win32 errors so the watchdog never
/// mistakes a permission failure for parent termination.
pub fn wait_for_parent_process_exit(parent_pid: u32) -> Result<(), String> {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ERROR_INVALID_PARAMETER_CODE: i32 = 87;
    if parent_pid == 0 {
        return Ok(());
    }

    // SAFETY: Opens `parent_pid` with minimal `SYNCHRONIZE` right and `bInheritHandle = FALSE`; checked via `last_os_error` on null.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, parent_pid) };
    if handle.is_null() {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER_CODE) {
            return Ok(());
        }
        return Err(format!(
            "OpenProcess(parent_pid={parent_pid}) failed: {err}"
        ));
    }

    // SAFETY: `handle` is a valid process handle opened with `SYNCHRONIZE`; `WaitForSingleObject(INFINITE)` blocks in the kernel with zero polling until exit.
    let wait_res = unsafe { WaitForSingleObject(handle, INFINITE) };
    // SAFETY: `handle` was returned by `OpenProcess` above and is closed exactly once here.
    unsafe {
        let _ = CloseHandle(handle);
    }

    if wait_res == WAIT_OBJECT_0 {
        Ok(())
    } else {
        Err(format!(
            "WaitForSingleObject(parent_pid={parent_pid}) returned 0x{wait_res:08X}"
        ))
    }
}

/// Standalone WAL crash-recovery replay helper used by `--recover-only` and `--watchdog`.
///
/// Verifies `IsWindow`, PID, and `process_start_time` so recycled HWNDs/PIDs are never mutated,
/// unhides/un-zooms each matching window, restores its shadow-compensated `restore_rect`, and
/// re-enables DWM transition animations.
#[must_use]
pub fn restore_windows_from_wal_entries(entries: &[RecoveryEntry]) -> RestoreSummary {
    let mut restored: usize = 0;
    let mut failed: usize = 0;
    let flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOCOPYBITS | SWP_ASYNCWINDOWPOS;

    for entry in entries {
        let hwnd = entry.handle.0 as HWND;
        if hwnd.is_null() {
            failed = failed.saturating_add(1);
            continue;
        }

        // SAFETY: Read-only kernel check verifying `hwnd` is still a valid window handle.
        if unsafe { IsWindow(hwnd) == 0 } {
            restored = restored.saturating_add(1);
            continue;
        }

        let mut pid: u32 = 0;
        // SAFETY: Thread-safe kernel metadata lookup borrowing `hwnd`; `pid` is a valid stack `u32`.
        let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        if entry.pid != 0 && pid != entry.pid {
            restored = restored.saturating_add(1);
            continue;
        }
        if entry.process_start_time != 0 {
            match query_process_start_time(pid) {
                Some(actual) if actual != entry.process_start_time => {
                    restored = restored.saturating_add(1);
                    continue;
                }
                Some(_) => {}
                None => {
                    failed = failed.saturating_add(1);
                    continue;
                }
            }
        }

        unhide_and_clear_zoom(hwnd);

        let insets = compute_window_shadow_insets(hwnd);
        let outer = expand_rect_for_shadow(entry.restore_rect, insets);
        // SAFETY: `SetWindowPos` with `SWP_ASYNCWINDOWPOS` is safe from any thread and never blocks on hung targets.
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

/// Focuses `hwnd` (or the shell desktop window when `hwnd` is null), using a tagged zero-delta
/// `INPUT_MOUSE` unlock ONLY if the initial `SetForegroundWindow` call fails.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn unlock_and_focus_window(hwnd: HWND, input_tag: usize) -> bool {
    let target = if hwnd.is_null() {
        // SAFETY: Read-only query returning the desktop shell window handle (may be null).
        let shell = unsafe { GetShellWindow() };
        if shell.is_null() {
            return false;
        }
        shell
    } else {
        hwnd
    };

    // SAFETY: Thread-safe foreground transfer request; always attempted before any input unlock.
    if unsafe { SetForegroundWindow(target) != 0 } {
        return true;
    }

    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: input_tag,
            },
        },
    };
    let cb_size = i32::try_from(std::mem::size_of::<INPUT>()).unwrap_or(0);
    // SAFETY: Off-hook zero-delta `INPUT_MOUSE` tagged with `input_tag` to satisfy Windows foreground lock; `input` is a valid stack struct.
    unsafe {
        let _ = SendInput(1, &raw const input, cb_size);
    }

    // SAFETY: Retry foreground transfer after zero-delta input unlock.
    unsafe { SetForegroundWindow(target) != 0 }
}

/// Disables or re-enables DWM open/close/show/hide transition animations on `hwnd`.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn set_dwm_transitions_disabled(hwnd: HWND, disabled: bool) {
    if hwnd.is_null() {
        return;
    }
    let val: i32 = i32::from(disabled);
    let size = u32::try_from(std::mem::size_of::<i32>()).unwrap_or(4);
    // SAFETY: `val` is a valid stack `BOOL` (`i32`) matching `size`; `DwmSetWindowAttribute` ignores/returns HRESULT on invalid or UIPI-restricted HWNDs.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            u32::try_from(DWMWA_TRANSITIONS_FORCEDISABLED).unwrap_or(3),
            (&raw const val).cast::<core::ffi::c_void>(),
            size,
        );
    }
}

/// Clears maximized state (`SW_RESTORE`) or reveals iconic/hidden windows without stealing focus (`SW_SHOWNOACTIVATE`).
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn unhide_and_clear_zoom(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    // SAFETY: Read-only kernel check for maximized state.
    if unsafe { IsZoomed(hwnd) != 0 } {
        // SAFETY: Asynchronous `ShowWindowAsync(SW_RESTORE)` clears maximized state without blocking on hung queues.
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        return;
    }
    // SAFETY: Read-only kernel check for minimized state.
    let iconic = unsafe { IsIconic(hwnd) != 0 };
    // SAFETY: Read-only kernel check for window visibility.
    let hidden = unsafe { IsWindowVisible(hwnd) == 0 };
    if iconic || hidden {
        // SAFETY: Asynchronous `ShowWindowAsync(SW_SHOWNOACTIVATE)` restores/reveals window without stealing focus.
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}

/// Hides a window onto an inactive workspace instantly via `ShowWindowAsync(SW_SHOWMINNOACTIVE)`
/// with DWM transitions disabled so it remains visible in global Windows `Alt+Tab` with zero animation.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn hide_window_minimized(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    set_dwm_transitions_disabled(hwnd, true);
    // SAFETY: Asynchronous `ShowWindowAsync(SW_SHOWMINNOACTIVE)` is documented, non-blocking, keeps the window in global `Alt+Tab`, and runs with zero animation because `DWMWA_TRANSITIONS_FORCEDISABLED` is set.
    unsafe { ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE) != 0 }
}

/// Saved chrome styles and outer frame for restoring a window after borderless fullscreen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullscreenSavedState {
    pub pid: u32,
    pub process_start_time: u64,
    pub style: u32,
    pub ex_style: u32,
    pub outer_rect: Rect,
    pub was_zoomed: bool,
}

const WS_CAPTION_MASK: u32 = 0x00C0_0000;
const WS_THICKFRAME_MASK: u32 = 0x0004_0000;
const WS_MINIMIZEBOX_MASK: u32 = 0x0002_0000;
const WS_MAXIMIZEBOX_MASK: u32 = 0x0001_0000;
const WS_SYSMENU_MASK: u32 = 0x0008_0000;
const FULLSCREEN_STRIP_STYLE_MASK: u32 = WS_CAPTION_MASK
    | WS_THICKFRAME_MASK
    | WS_MINIMIZEBOX_MASK
    | WS_MAXIMIZEBOX_MASK
    | WS_SYSMENU_MASK;

const WS_EX_DLGMODALFRAME_MASK: u32 = 0x0000_0001;
const WS_EX_WINDOWEDGE_MASK: u32 = 0x0000_0100;
const WS_EX_CLIENTEDGE_MASK: u32 = 0x0000_0200;
const WS_EX_STATICEDGE_MASK: u32 = 0x0002_0000;
const FULLSCREEN_STRIP_EX_STYLE_MASK: u32 = WS_EX_DLGMODALFRAME_MASK
    | WS_EX_WINDOWEDGE_MASK
    | WS_EX_CLIENTEDGE_MASK
    | WS_EX_STATICEDGE_MASK;

/// Strips standard window chrome bits from `(style, ex_style)` for borderless fullscreen.
#[must_use]
pub const fn borderless_fullscreen_styles(style: u32, ex_style: u32) -> (u32, u32) {
    (
        style & !FULLSCREEN_STRIP_STYLE_MASK,
        ex_style & !FULLSCREEN_STRIP_EX_STYLE_MASK,
    )
}

#[link(name = "kernel32")]
// SAFETY: Standard Win32 `kernel32.dll` symbol `SetLastError` clearing this thread's error code before `GetWindowLongPtrW`.
unsafe extern "system" {
    fn SetLastError(dw_err_code: u32);
}

fn query_hwnd_identity(hwnd: HWND) -> (u32, u64) {
    let mut pid: u32 = 0;
    // SAFETY: (a) Thread-safe kernel metadata lookup borrowing `hwnd`. (b) `pid` is a valid stack `u32`. (c) Non-reentrant. (d) Zero `pid` indicates failure.
    let _tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    let start_time = query_process_start_time(pid).unwrap_or(0);
    (pid, start_time)
}

fn matches_fullscreen_identity(saved: FullscreenSavedState, hwnd: HWND) -> bool {
    let (pid, start_time) = query_hwnd_identity(hwnd);
    if saved.pid != 0 && pid != saved.pid {
        return false;
    }
    if saved.process_start_time != 0 && start_time != saved.process_start_time {
        return false;
    }
    true
}

fn capture_fullscreen_saved_state(hwnd: HWND) -> Result<FullscreenSavedState, String> {
    // SAFETY: (a) Read-only kernel check for minimized state. (b) `hwnd` validated via `IsWindow`. (c) Non-reentrant. (d) Returns non-zero if iconic.
    if unsafe { IsIconic(hwnd) != 0 } {
        return Err("cannot enter borderless fullscreen while window is minimized".to_owned());
    }

    let (pid, process_start_time) = query_hwnd_identity(hwnd);

    // SAFETY: (a) Clears calling thread's last error before `GetWindowLongPtrW` so a 0 return can be distinguished from error. (b) No pointers. (c) Non-reentrant. (d) Void.
    unsafe { SetLastError(0) };
    // SAFETY: (a) Cross-thread style read is safe for valid `hwnd`.
    // (b) `hwnd` validated by caller via `IsWindow`.
    // (c) Kernel metadata read; non-reentrant.
    // (d) Checked via `GetLastError()` immediately below.
    let style_raw = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    // SAFETY: (a) Reads calling thread's last error set by `GetWindowLongPtrW`. (b) No pointers. (c) Non-reentrant. (d) Returns Win32 error code.
    if style_raw == 0 && unsafe { GetLastError() } != 0 {
        return Err("GetWindowLongPtrW(GWL_STYLE) failed".to_owned());
    }
    let style = u32::try_from(style_raw.cast_unsigned() & 0xFFFF_FFFF).unwrap_or(0);

    // SAFETY: (a) Clears calling thread's last error before `GetWindowLongPtrW`. (b) No pointers. (c) Non-reentrant. (d) Void.
    unsafe { SetLastError(0) };
    // SAFETY: Same as `GWL_STYLE` above for extended window styles.
    let ex_style_raw = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    // SAFETY: (a) Reads calling thread's last error set by `GetWindowLongPtrW`. (b) No pointers. (c) Non-reentrant. (d) Returns Win32 error code.
    if ex_style_raw == 0 && unsafe { GetLastError() } != 0 {
        return Err("GetWindowLongPtrW(GWL_EXSTYLE) failed".to_owned());
    }
    let ex_style = u32::try_from(ex_style_raw.cast_unsigned() & 0xFFFF_FFFF).unwrap_or(0);

    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: (a) Thread-safe bounds query.
    // (b) `rc` is a valid stack `RECT` out-parameter.
    // (c) Kernel read; non-reentrant.
    // (d) Returns 0 on failure, mapped to `Err`.
    if unsafe { GetWindowRect(hwnd, &raw mut rc) == 0 } {
        return Err("GetWindowRect failed while saving fullscreen state".to_owned());
    }
    // SAFETY: (a) Read-only kernel check for maximized state.
    // (b) `hwnd` validated by caller via `IsWindow`.
    // (c) Pure kernel read; non-reentrant.
    // (d) Returns 0 if not zoomed.
    let was_zoomed = unsafe { IsZoomed(hwnd) != 0 };

    Ok(FullscreenSavedState {
        pid,
        process_start_time,
        style,
        ex_style,
        outer_rect: rect_from_win32(rc),
        was_zoomed,
    })
}

fn style_bits_to_long_ptr(bits: u32) -> isize {
    usize::try_from(bits).unwrap_or(0).cast_signed()
}

/// Toggles borderless fullscreen mode on `hwnd` using `saved` to preserve and restore original
/// window styles, outer frame rect, and maximized state.
///
/// Verifies `(pid, process_start_time)` so recycled HWNDs never inherit another window's saved
/// styles, resolves target monitor before inserting into `saved`, and retains saved entries if
/// restore fails.
///
/// Uses `SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS` so style changes
/// apply without activating, reordering, or blocking on hung target queues.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn set_window_borderless_fullscreen<S: std::hash::BuildHasher>(
    hwnd: HWND,
    enable: bool,
    saved: &mut HashMap<u64, FullscreenSavedState, S>,
) -> Result<bool, String> {
    if hwnd.is_null() {
        return Err("null window handle".to_owned());
    }

    // SAFETY: (a) Thread-safe kernel window validity check.
    // (b) `hwnd` is checked non-null above.
    // (c) Pure kernel read; non-reentrant.
    // (d) Returns 0 for destroyed/invalid handles, mapped to `Err`.
    if unsafe { IsWindow(hwnd) == 0 } {
        return Err("invalid window handle".to_owned());
    }

    let key = hwnd as usize as u64;
    let flags = SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS;

    if enable {
        let Some(monitor_frame) = query_window_monitor_frame(hwnd) else {
            return Err("MonitorFromWindow returned no monitor for fullscreen target".to_owned());
        };
        let mon_rect = Rect::new(
            monitor_frame.left,
            monitor_frame.top,
            monitor_frame.right.saturating_sub(monitor_frame.left),
            monitor_frame.bottom.saturating_sub(monitor_frame.top),
        );

        let existing = saved
            .get(&key)
            .copied()
            .filter(|s| matches_fullscreen_identity(*s, hwnd));
        let prev = match existing {
            Some(s) => s,
            None => capture_fullscreen_saved_state(hwnd)?,
        };

        let (new_style, new_ex_style) = borderless_fullscreen_styles(prev.style, prev.ex_style);

        // SAFETY: (a) Async cross-thread window style update.
        // (b) `hwnd` validated above; style bits are masked to remove chrome only.
        // (c) No synchronous callback into our state.
        // (d) `SetWindowLongPtrW` may return 0 if previous value was 0; final `SetWindowPos` result reports success.
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style_bits_to_long_ptr(new_style));
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style_bits_to_long_ptr(new_ex_style));
        }

        if prev.was_zoomed {
            // SAFETY: (a) `ShowWindowAsync` is safe from any thread without blocking.
            // (b) `hwnd` validated above.
            // (c) Posted asynchronously; non-reentrant.
            // (d) Return value ignored because `SetWindowPos` immediately enforces full monitor rect.
            unsafe {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
        }

        // SAFETY: (a) `SWP_ASYNCWINDOWPOS` avoids blocking on hung target window threads.
        // (b) `hwnd` validated above; `hwndInsertAfter` is null (unused due to `SWP_NOZORDER`).
        // (c) Asynchronous frame-change request; non-reentrant.
        // (d) Returns `BOOL` mapped to `Ok(bool)`.
        let ok = unsafe {
            SetWindowPos(
                hwnd,
                ptr::null_mut(),
                mon_rect.x,
                mon_rect.y,
                mon_rect.width,
                mon_rect.height,
                flags,
            )
        };
        if ok != 0 {
            saved.insert(key, prev);
            Ok(true)
        } else {
            Ok(false)
        }
    } else {
        let Some(&prev) = saved.get(&key) else {
            return Ok(false);
        };
        if !matches_fullscreen_identity(prev, hwnd) {
            saved.remove(&key);
            return Ok(false);
        }

        // SAFETY: (a) Async cross-thread style restore.
        // (b) `hwnd` validated above; restoring exact style bits captured on enable.
        // (c) No synchronous callback into our state.
        // (d) Final `SetWindowPos` result reports success.
        unsafe {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style_bits_to_long_ptr(prev.style));
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style_bits_to_long_ptr(prev.ex_style));
        }

        let ok = if prev.was_zoomed {
            // SAFETY: (a) `ShowWindowAsync` is safe from any thread without blocking.
            // (b) `hwnd` validated above.
            // (c) Posted asynchronously; non-reentrant.
            // (d) Re-maximizes without clobbering the window's normal rect.
            unsafe { ShowWindowAsync(hwnd, SW_MAXIMIZE) != 0 }
        } else {
            // SAFETY: (a) `SWP_ASYNCWINDOWPOS` avoids blocking on hung target window threads.
            // (b) `hwnd` validated above; restoring exact outer frame captured on enable.
            // (c) Asynchronous frame-change request; non-reentrant.
            // (d) Returns `BOOL` mapped to `bool`.
            unsafe {
                SetWindowPos(
                    hwnd,
                    ptr::null_mut(),
                    prev.outer_rect.x,
                    prev.outer_rect.y,
                    prev.outer_rect.width,
                    prev.outer_rect.height,
                    flags,
                ) != 0
            }
        };
        if ok {
            saved.remove(&key);
        }
        Ok(ok)
    }
}

/// Formats diagnostic metadata for `hwnd` (HWND, class, title, exe, pid, style, exstyle, outer & visible rects).
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn format_window_debug_info(hwnd: HWND) -> String {
    let Some(win) = snapshot_window(hwnd) else {
        return format!("hwnd=0x{:X} <invalid>", hwnd as usize);
    };
    let outer = Rect::new(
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
    let visible = visible_window_rect(hwnd);
    format!(
        "hwnd=0x{:X} class={:?} title={:?} exe={:?} pid={} style=0x{:08X} exstyle=0x{:08X} outer={:?} visible={:?}",
        win.handle.0,
        win.snapshot.class,
        win.title,
        win.snapshot.host.executable,
        win.snapshot.host.pid,
        win.snapshot.style,
        win.snapshot.ex_style,
        outer,
        visible,
    )
}

// SAFETY: Win32 `WNDENUMPROC` callback invoked synchronously inside `enumerate_top_level_windows`; body is wrapped in `catch_unwind` so panics never unwind across FFI.
unsafe extern "system" fn enum_window_proc(hwnd: HWND, data: LPARAM) -> BOOL {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data == 0 || hwnd.is_null() {
            return 1;
        }

        // SAFETY: `data` points to the live `EnumWindowsContext` on `enumerate_top_level_windows`'s stack for this synchronous single-threaded callback.
        let ctx = unsafe { &mut *(data as *mut EnumWindowsContext) };
        if let Some(win) = snapshot_window_with_quns(hwnd, ctx.foreground, ctx.quns) {
            ctx.windows.push(win);
        }

        1 // Continue enumeration.
    }));

    result.unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_instance_mutex_acquire_duplicate_and_reacquire_after_drop() {
        let pid = std::process::id();
        let name = format!(r"Local\AeroGridTestMutex-{pid}-single-instance");

        let first = SingleInstanceMutex::acquire_named(&name);
        let guard = match first {
            Ok(SingleInstanceOutcome::Acquired(g)) => g,
            other => panic!("expected first acquire to succeed, got {other:?}"),
        };

        let second = SingleInstanceMutex::acquire_named(&name);
        assert!(
            matches!(second, Ok(SingleInstanceOutcome::AlreadyExists)),
            "expected AlreadyExists on second acquire, got {second:?}"
        );

        drop(guard);

        let third = SingleInstanceMutex::acquire_named(&name);
        assert!(
            matches!(third, Ok(SingleInstanceOutcome::Acquired(_))),
            "expected reacquire after drop to succeed, got {third:?}"
        );
    }

    #[test]
    fn enumerate_monitors_returns_physical_monitor_with_positive_dimensions_and_scale() {
        let monitors = enumerate_monitors();
        assert!(!monitors.is_empty(), "expected at least one monitor");
        for m in &monitors {
            assert_eq!(m.coord_space, CoordSpace::Physical);
            assert!(m.rect.width > 0, "monitor width must be positive: {m:?}");
            assert!(m.rect.height > 0, "monitor height must be positive: {m:?}");
            assert!(
                m.scale_factor.is_finite() && m.scale_factor > 0.0,
                "monitor scale_factor must be positive: {m:?}"
            );
        }
    }

    #[test]
    fn ensure_per_monitor_v2_dpi_succeeds() {
        let res = ensure_per_monitor_v2_dpi();
        assert!(res.is_ok(), "ensure_per_monitor_v2_dpi failed: {res:?}");
    }

    #[test]
    fn query_process_start_time_for_self_is_positive() {
        let t = query_process_start_time(std::process::id());
        assert!(
            matches!(t, Some(ts) if ts > 0),
            "expected positive start time for current process, got {t:?}"
        );
    }

    #[test]
    fn enumerate_top_level_windows_runs_cleanly() {
        let windows = enumerate_top_level_windows();
        for w in &windows {
            assert_ne!(w.handle.0, 0);
        }
    }

    #[test]
    fn expand_rect_for_shadow_expands_outward_with_saturation() {
        let target = Rect::new(100, 200, 800, 600);
        let insets = ShadowInsets {
            left: 7,
            top: 0,
            right: 7,
            bottom: 7,
        };
        assert_eq!(
            expand_rect_for_shadow(target, insets),
            Rect::new(93, 200, 814, 607)
        );

        let near_min = Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX);
        assert_eq!(
            expand_rect_for_shadow(near_min, insets),
            Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX)
        );
    }

    #[test]
    fn get_cursor_position_returns_some() {
        let pos = get_cursor_position();
        assert!(pos.is_some(), "expected GetCursorPos to succeed");
    }

    #[test]
    fn format_window_debug_info_invalid_hwnd_returns_invalid_marker() {
        let info = format_window_debug_info(0xDEAD_BEEF_usize as HWND);
        assert!(
            info.contains("<invalid>"),
            "expected <invalid> marker for dead HWND, got: {info}"
        );
    }

    #[test]
    fn wait_for_parent_process_exit_handles_zero_and_dead_pid() {
        assert!(wait_for_parent_process_exit(0).is_ok());
        // PID u32::MAX does not exist, so OpenProcess returns null -> Ok(()).
        assert!(wait_for_parent_process_exit(u32::MAX).is_ok());
    }

    #[test]
    fn restore_windows_from_wal_entries_skips_dead_hwnd_cleanly() {
        use aero_platform::HideMethod;

        let summary = restore_windows_from_wal_entries(&[RecoveryEntry {
            handle: PlatformWindowHandle(0xDEAD_BEEF),
            pid: 0,
            process_start_time: 0,
            restore_rect: Rect::new(0, 0, 800, 600),
            parked_corner_pos: None,
            hide_method: HideMethod::Win32Cloak,
            taskbar_removed: false,
            parked_size: None,
        }]);
        assert!(summary.all_restored());
        assert_eq!(summary.restored, 1);
    }

    #[test]
    fn hit_test_window_at_cursor_runs_cleanly() {
        if let Some(pos) = get_cursor_position() {
            let hit = hit_test_window_at(pos);
            assert!(matches!(
                hit,
                PointerHit::OsWindow(_) | PointerHit::NonWindowUi
            ));
        }
    }

    #[test]
    fn shrink_work_area_for_auto_hide_handles_all_edges_and_already_shrunk() {
        let mon = Rect::new(0, 0, 1920, 1080);

        // Full work area shrinks on each edge by inset_px.
        assert_eq!(
            shrink_work_area_for_auto_hide(mon, mon, ABE_LEFT, 3),
            Rect::new(3, 0, 1917, 1080)
        );
        assert_eq!(
            shrink_work_area_for_auto_hide(mon, mon, ABE_TOP, 3),
            Rect::new(0, 3, 1920, 1077)
        );
        assert_eq!(
            shrink_work_area_for_auto_hide(mon, mon, ABE_RIGHT, 3),
            Rect::new(0, 0, 1917, 1080)
        );
        assert_eq!(
            shrink_work_area_for_auto_hide(mon, mon, ABE_BOTTOM, 3),
            Rect::new(0, 0, 1920, 1077)
        );

        // Already-shrunk work areas (e.g., visible taskbar or bar) remain unchanged.
        assert_eq!(
            shrink_work_area_for_auto_hide(Rect::new(48, 0, 1872, 1080), mon, ABE_LEFT, 3),
            Rect::new(48, 0, 1872, 1080)
        );
        assert_eq!(
            shrink_work_area_for_auto_hide(Rect::new(0, 32, 1920, 1048), mon, ABE_TOP, 3),
            Rect::new(0, 32, 1920, 1048)
        );
        assert_eq!(
            shrink_work_area_for_auto_hide(Rect::new(0, 0, 1872, 1080), mon, ABE_RIGHT, 3),
            Rect::new(0, 0, 1872, 1080)
        );
        assert_eq!(
            shrink_work_area_for_auto_hide(Rect::new(0, 0, 1920, 1032), mon, ABE_BOTTOM, 3),
            Rect::new(0, 0, 1920, 1032)
        );

        // Partially shrunk work area only shrinks the remaining difference.
        assert_eq!(
            shrink_work_area_for_auto_hide(Rect::new(0, 0, 1920, 1079), mon, ABE_BOTTOM, 4),
            Rect::new(0, 0, 1920, 1076)
        );

        // Negative monitor origin (secondary monitor to the left).
        let neg_mon = Rect::new(-1920, -100, 1920, 1080);
        assert_eq!(
            shrink_work_area_for_auto_hide(neg_mon, neg_mon, ABE_LEFT, 2),
            Rect::new(-1918, -100, 1918, 1080)
        );
        assert_eq!(
            shrink_work_area_for_auto_hide(neg_mon, neg_mon, ABE_BOTTOM, 2),
            Rect::new(-1920, -100, 1920, 1078)
        );

        // Zero/negative inset and unknown edge are no-ops.
        assert_eq!(shrink_work_area_for_auto_hide(mon, mon, ABE_BOTTOM, 0), mon);
        assert_eq!(
            shrink_work_area_for_auto_hide(mon, mon, ABE_BOTTOM, -2),
            mon
        );
        assert_eq!(shrink_work_area_for_auto_hide(mon, mon, 99, 4), mon);
    }

    #[test]
    fn is_d3d_fullscreen_window_matches_stage4_policy() {
        let mon = Frame {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let exact = mon;
        let larger = Frame {
            left: -2,
            top: -2,
            right: 1922,
            bottom: 1082,
        };
        let smaller = Frame {
            left: 1,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        assert!(is_d3d_fullscreen_window(
            QUNS_RUNNING_D3D_FULL_SCREEN,
            true,
            exact,
            Some(mon),
            false
        ));
        assert!(is_d3d_fullscreen_window(
            QUNS_RUNNING_D3D_FULL_SCREEN,
            true,
            larger,
            Some(mon),
            false
        ));

        // Zero tolerance on coverage.
        assert!(!is_d3d_fullscreen_window(
            QUNS_RUNNING_D3D_FULL_SCREEN,
            true,
            smaller,
            Some(mon),
            false
        ));
        // Wrong QUNS state.
        assert!(!is_d3d_fullscreen_window(
            2, // QUNS_BUSY
            true,
            exact,
            Some(mon),
            false
        ));
        // Background window must never be marked D3D fullscreen.
        assert!(!is_d3d_fullscreen_window(
            QUNS_RUNNING_D3D_FULL_SCREEN,
            false,
            exact,
            Some(mon),
            false
        ));
        // Spanning windows rejected.
        assert!(!is_d3d_fullscreen_window(
            QUNS_RUNNING_D3D_FULL_SCREEN,
            true,
            exact,
            Some(mon),
            true
        ));
        // Missing or degenerate monitor rejected.
        assert!(!is_d3d_fullscreen_window(
            QUNS_RUNNING_D3D_FULL_SCREEN,
            true,
            exact,
            None,
            false
        ));
        assert!(!is_d3d_fullscreen_window(
            QUNS_RUNNING_D3D_FULL_SCREEN,
            true,
            exact,
            Some(Frame {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1080,
            }),
            false
        ));
    }

    #[test]
    fn borderless_fullscreen_styles_strips_only_chrome_bits() {
        let style = 0x14CF_0000; // WS_VISIBLE | WS_CLIPSIBLINGS | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX
        let ex_style = 0x0002_0301 | 0x0004_0000; // chrome ex-styles + WS_EX_APPWINDOW
        let (new_style, new_ex_style) = borderless_fullscreen_styles(style, ex_style);
        assert_eq!(new_style, 0x1400_0000);
        assert_eq!(new_ex_style, 0x0004_0000);
    }

    #[test]
    fn set_window_borderless_fullscreen_rejects_null_and_invalid_hwnd() {
        let mut saved = HashMap::new();
        assert!(set_window_borderless_fullscreen(ptr::null_mut(), true, &mut saved).is_err());
        assert!(
            set_window_borderless_fullscreen(0xDEAD_BEEF_usize as HWND, true, &mut saved).is_err()
        );
        assert!(saved.is_empty());
    }

    #[test]
    fn query_user_notification_state_returns_some_on_windows() {
        assert!(query_user_notification_state().is_some());
    }
}
