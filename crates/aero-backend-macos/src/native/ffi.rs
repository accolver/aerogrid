#![allow(unsafe_code)]

//! Audited raw macOS C/FFI shims (`TDD.md §7.1`, `AGENTS.md §4–§5`).
//!
//! Strictly limited to the 3 documented shims:
//! 1. `_AXUIElementGetWindow` (`ApplicationServices.framework`)
//! 2. 8 Carbon event-hotkey functions linked strictly via `Carbon.framework` (never private subframeworks)
//! 3. `libSystem` `proc_pidinfo(PROC_PIDTBSDINFO)` for zombie-aware anti-PID-recycling start time,
//!    plus GCD signal-mask helpers and safe `aerospaced-watchdog` child spawning (`C4`).

use std::ffi::c_void;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use objc2_application_services::{AXError, AXUIElement};

// --- Shim 1: Private `_AXUIElementGetWindow` (`ApplicationServices.framework`) ---

#[link(name = "ApplicationServices", kind = "framework")]
// SAFETY: `_AXUIElementGetWindow` is a stable macOS SPI in `ApplicationServices.framework`
// taking a valid `AXUIElement` pointer and writing a `u32` `CGWindowID` to `out_window_id`.
unsafe extern "C" {
    pub(crate) fn _AXUIElementGetWindow(
        element: *const AXUIElement,
        out_window_id: *mut u32,
    ) -> AXError;
}

// --- Shim 2: Carbon Global Hotkeys (linked strictly via `Carbon.framework`, NEVER `HIToolbox`) ---

pub(crate) type EventTargetRef = *mut c_void;
pub(crate) type EventHandlerRef = *mut c_void;
pub(crate) type EventHandlerCallRef = *mut c_void;
pub(crate) type EventRef = *mut c_void;
pub(crate) type EventHotKeyRef = *mut c_void;
pub(crate) type OSStatus = i32;

pub(crate) const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
pub(crate) const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
pub(crate) const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
pub(crate) const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
pub(crate) const EVENT_NOT_HANDLED_ERR: OSStatus = -9874;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EventTypeSpec {
    pub event_class: u32,
    pub event_kind: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EventHotKeyID {
    pub signature: u32,
    pub id: u32,
}

// SAFETY: Type alias for Carbon's `EventHandlerProcPtr` callback invoked on the macOS Main Thread.
pub(crate) type EventHandlerUPP = unsafe extern "C" fn(
    next_handler: EventHandlerCallRef,
    event: EventRef,
    user_data: *mut c_void,
) -> OSStatus;

#[link(name = "Carbon", kind = "framework")]
// SAFETY: Standard macOS Carbon Event Manager C ABI functions linked via umbrella `Carbon.framework`
// (never directly against private subframeworks; `TDD.md §7.1`, `AGENTS.md §4`).
unsafe extern "C" {
    pub(crate) fn GetApplicationEventTarget() -> EventTargetRef;
    pub(crate) fn InstallEventHandler(
        target: EventTargetRef,
        handler: EventHandlerUPP,
        num_types: usize,
        list: *const EventTypeSpec,
        user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    pub(crate) fn RemoveEventHandler(handler_ref: EventHandlerRef) -> OSStatus;
    pub(crate) fn CallNextEventHandler(
        next_handler: EventHandlerCallRef,
        event: EventRef,
    ) -> OSStatus;
    pub(crate) fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    pub(crate) fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
    pub(crate) fn GetEventParameter(
        in_event: EventRef,
        in_name: u32,
        in_desired_type: u32,
        out_actual_type: *mut u32,
        in_buffer_size: usize,
        out_actual_size: *mut usize,
        out_data: *mut c_void,
    ) -> OSStatus;
    pub(crate) fn IsSecureEventInputEnabled() -> u8;
}

// --- Shim 3: `libSystem` `proc_pidinfo(PROC_PIDTBSDINFO)` anti-PID-recycling & zombie check (`H6`) ---

/// Returns the process creation timestamp in microseconds since Unix epoch, or `None` if the
/// process does not exist, is a zombie (`SZOMB`), or cannot be queried (`TDD.md §7.1`, `H6`).
#[must_use]
pub fn process_start_time_us(pid: u32) -> Option<u64> {
    let pid_i32 = libc::pid_t::try_from(pid).ok()?;
    if pid_i32 <= 0 {
        return None;
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let expected_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: `info` is valid aligned writable storage of `expected_size` bytes for
    // `PROC_PIDTBSDINFO`; `proc_pidinfo` writes at most `expected_size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast::<libc::c_void>(),
            expected_size,
        )
    };
    if n < expected_size || expected_size <= 0 {
        return None;
    }
    // SAFETY: `proc_pidinfo` returned `>= size_of::<libc::proc_bsdinfo>()`, initializing `info`.
    let info = unsafe { info.assume_init() };
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    let start_us = info
        .pbi_start_tvsec
        .saturating_mul(1_000_000)
        .saturating_add(info.pbi_start_tvusec);
    (start_us != 0).then_some(start_us)
}

/// Ignores default `SIGTERM`/`SIGINT` dispositions process-wide so GCD `DISPATCH_SOURCE_TYPE_SIGNAL`
/// reliably receives termination signals on the Main Queue without POSIX signal-handler UB (`C4`).
///
/// Any spawned child processes (e.g., `aerospaced-watchdog`, `exec-and-forget`) MUST reset
/// `SIGTERM`/`SIGINT` back to `SIG_DFL` in `pre_exec` so they do not inherit `SIG_IGN`.
pub(crate) fn ignore_termination_signals_for_gcd() {
    // SAFETY: Setting `SIG_IGN` for `SIGTERM`/`SIGINT` is async-signal-safe and required by Apple's
    // `dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL)` documentation.
    unsafe {
        let _ = libc::signal(libc::SIGTERM, libc::SIG_IGN);
        let _ = libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
}

/// Spawns sibling `aerospaced-watchdog` in its own process group (`process_group(0)` via Apple's
/// `posix_spawn` fast path, avoiding `fork()` after `AppKit`/Tokio initialization, `M6`), immune
/// to `killall AeroSpaceRS` with an inherited `CLOEXEC` stdin pipe (`C4`, `H5`).
///
/// Must be called BEFORE `ignore_termination_signals_for_gcd()` so the watchdog naturally inherits
/// default `SIGTERM`/`SIGINT` dispositions without needing `pre_exec` (`M6`).
///
/// # Errors
/// Returns an `io::Error` if the watchdog binary cannot be spawned.
pub fn spawn_macos_watchdog_child(
    watchdog_bin: &Path,
    socket_path: &Path,
    wal_path: &Path,
    parent_pid: u32,
) -> io::Result<Child> {
    let mut cmd = Command::new(watchdog_bin);
    cmd.arg("--parent-pid")
        .arg(parent_pid.to_string())
        .arg("--socket")
        .arg(socket_path)
        .arg("--wal-path")
        .arg(wal_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    cmd.spawn()
}
