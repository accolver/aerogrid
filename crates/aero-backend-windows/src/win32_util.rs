//! Win32 FFI helper utilities for `aero-backend-windows` (`TDD.md §9`).
//!
//! Every `unsafe` block carries a `// SAFETY:` justification covering thread affinity,
//! handle/pointer validity & ownership, non-reentrancy, and error handling.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::time::Instant;

use aero_classify::win32::{App, Desktop, Frame, Win32WindowSnapshot};
use aero_platform::{CoordSpace, MonitorInfo, PlatformWindowHandle, Rect, SimInstant};

/// Converts elapsed monotonic time since `origin` into a saturating [`SimInstant`] in microseconds.
#[must_use]
pub fn now_sim(origin: Instant) -> SimInstant {
    SimInstant(u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX))
}
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, FILETIME, GetLastError, HANDLE, HWND,
    LPARAM, LocalFree, RECT,
};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromWindow,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcessId, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    GetDpiForSystem, GetThreadDpiAwarenessContext, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC};
use windows_sys::core::BOOL;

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
// SAFETY: Matches the exact Windows `shell32.dll` `ShellExecuteExW` ABI signature with `ShellExecuteInfoW`.
unsafe extern "system" {
    fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> BOOL;
}
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetForegroundWindow, GetWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, MONITORINFOF_PRIMARY, RealGetWindowClassW, SW_HIDE,
};

/// `SDDL_REVISION_1` constant from `sddl.h`.
const SDDL_REVISION_1: u32 = 1;

/// Single-instance mutex name (`TDD.md §9.1`).
pub const SINGLE_INSTANCE_MUTEX_NAME: &str = r"Local\AeroGridDaemon-SingleInstance";

/// Mandatory label SDDL granting Medium-IL no-write access (`TDD.md §9.1, §9.4`).
const MEDIUM_IL_NO_WRITE_SDDL: &str = "S:(ML;;NW;;;ME)";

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

/// Enumerates active display monitors in `CoordSpace::Physical` with `scale_factor = dpi / 96.0`.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    let user_data = (&raw mut monitors) as LPARAM;

    // SAFETY: `monitors` lives for the synchronous `EnumDisplayMonitors` call; `enum_monitor_proc` catches all panics and retains no OS handles.
    let _ok = unsafe {
        EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(enum_monitor_proc),
            user_data,
        )
    };

    monitors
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

        // SAFETY: `data` points to the live `Vec<MonitorInfo>` on `enumerate_monitors`'s stack for this synchronous single-threaded callback; `GetMonitorInfoW`/`GetDpiForMonitor` do not re-enter `EnumDisplayMonitors`.
        let monitors = unsafe { &mut *(data as *mut Vec<MonitorInfo>) };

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
            format!("monitor-{}", monitors.len())
        } else {
            name.clone()
        };

        monitors.push(MonitorInfo {
            id,
            name,
            is_primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            rect: rect_from_win32(mi.monitorInfo.rcMonitor),
            work_area: rect_from_win32(mi.monitorInfo.rcWork),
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
    windows: Vec<EnumeratedWin32Window>,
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
    let mut ctx = EnumWindowsContext {
        foreground,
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

// SAFETY: Win32 `WNDENUMPROC` callback invoked synchronously inside `enumerate_top_level_windows`; body is wrapped in `catch_unwind` so panics never unwind across FFI.
unsafe extern "system" fn enum_window_proc(hwnd: HWND, data: LPARAM) -> BOOL {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data == 0 || hwnd.is_null() {
            return 1;
        }

        // SAFETY: `data` points to the live `EnumWindowsContext` on `enumerate_top_level_windows`'s stack for this synchronous single-threaded callback.
        let ctx = unsafe { &mut *(data as *mut EnumWindowsContext) };

        // SAFETY: Read-only kernel check verifying `hwnd` is still a valid window handle.
        let valid = unsafe { IsWindow(hwnd) != 0 };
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

        ctx.windows.push(EnumeratedWin32Window {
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
                desktop: Desktop::Unknown,
                style,
                ex_style,
                owner_visible,
                class,
                host: App { pid, executable },
                hosted_child: None,
                splash: false,
                frame,
                monitor,
                spans_monitors: false,
                foreground: hwnd == ctx.foreground,
                d3d_fullscreen: false,
            },
        });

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
}
