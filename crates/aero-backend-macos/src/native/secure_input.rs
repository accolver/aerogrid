#![allow(unsafe_code)]

//! macOS Secure Event Input debounced monitor and RAII `IOKit` `IOConsoleUsers` culprit resolver
//! (`TDD.md §7.3.4`, `C4`, `C5`).
//!
//! Hard invariants enforced here:
//! - NEVER subscribes to `kAXFocusedUIElementChangedNotification` (avoids 50–500 Hz Chromium /
//!   Electron AX tree instantiation and preserves `< 0.1%` idle CPU & `< 40 MB` RSS, `C4`).
//! - Probes `IsSecureEventInputEnabled()` strictly on the Main Thread, debounced `>= 250 ms`,
//!   driven only by `NSWorkspaceDidActivateApplicationNotification`, `AXFocusedWindowChanged`,
//!   `LeftMouseUp`, and an active-only `1.5 s` timer (0 Hz when Secure Input is off or locked).
//! - Queries `IOKit` `IOConsoleUsers` on activation and active timer ticks
//!   with an RAII [`OwnedIoObject`] calling `IOObjectRelease` unconditionally in `Drop` (`C5`).
//! - Filters `IOConsoleUsers` for the active console Fast User Switching session
//!   (`kCGSSessionOnConsoleKey == true && kCGSSessionUserIDKey == geteuid()`).

use std::ffi::{CStr, c_void};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFNumberType, CFRetained, CFString, CFType,
};
use objc2_io_kit::{
    IOObjectRelease, IORegistryEntryCreateCFProperty, IORegistryGetRootEntry, io_object_t,
    kIOMainPortDefault,
};

use crate::native::carbon::CarbonHotkeyManager;

/// Minimum interval between `IsSecureEventInputEnabled()` probes on the Main Thread (`250 ms`, `C4`).
pub(crate) const SECURE_INPUT_DEBOUNCE: Duration = Duration::from_millis(250);

/// Active-only poll cadence while Secure Input is engaged (`1.5 s`; 0 Hz when off or locked, `C4`).
pub(crate) const SECURE_INPUT_ACTIVE_POLL: Duration = Duration::from_millis(1500);

/// Resolved Secure Event Input culprit info for the non-activating HUD and tray menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecureInputCulprit {
    pub pid: Option<u32>,
    pub display_name: String,
    pub exited: bool,
    start_time: Option<u64>,
}

/// RAII wrapper guaranteeing `IOObjectRelease` runs on every exit path (`C5`).
struct OwnedIoObject(io_object_t);

impl OwnedIoObject {
    fn from_raw(raw: io_object_t) -> Option<Self> {
        (raw != 0).then_some(Self(raw))
    }

    const fn raw(&self) -> io_object_t {
        self.0
    }
}

impl Drop for OwnedIoObject {
    fn drop(&mut self) {
        if self.0 != 0 {
            let _ = IOObjectRelease(self.0);
        }
    }
}

/// Main-Thread-confined Secure Input state machine (`C4`, `C5`).
#[derive(Debug, Default)]
pub(crate) struct SecureInputTracker {
    active: bool,
    screen_locked: bool,
    display_asleep: bool,
    culprit: Option<SecureInputCulprit>,
    last_probe_at: Option<Instant>,
}

/// Transition returned by [`SecureInputTracker::probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SecureInputUpdate {
    Unchanged,
    Activated(SecureInputCulprit),
    Deactivated,
}

impl SecureInputTracker {
    const fn is_suppressed(&self) -> bool {
        self.screen_locked || self.display_asleep
    }

    /// Updates distributed screen-lock / session-active state (`com.apple.screenIsLocked` /
    /// `SessionDidResignActive`). Kept distinct from display sleep so display wake onto the lock
    /// screen does not prematurely clear screen-lock suppression (`Review #1 #4`).
    pub(crate) fn set_screen_locked(&mut self, locked: bool) -> SecureInputUpdate {
        let was_suppressed = self.is_suppressed();
        self.screen_locked = locked;
        self.reconcile_suppression(was_suppressed)
    }

    /// Updates display sleep/wake suppression (`ScreensDidSleep` / `ScreensDidWake`).
    pub(crate) fn set_display_asleep(&mut self, asleep: bool) -> SecureInputUpdate {
        let was_suppressed = self.is_suppressed();
        self.display_asleep = asleep;
        self.reconcile_suppression(was_suppressed)
    }

    fn reconcile_suppression(&mut self, was_suppressed: bool) -> SecureInputUpdate {
        let now_suppressed = self.is_suppressed();
        if was_suppressed == now_suppressed {
            return SecureInputUpdate::Unchanged;
        }
        if now_suppressed {
            if self.active {
                // Clear `active` + `culprit` so unlock re-runs the full `false -> true` HUD/timer
                // activation path if Secure Input is still held after unlock (`Review #1 #4`).
                self.active = false;
                self.culprit = None;
                SecureInputUpdate::Deactivated
            } else {
                SecureInputUpdate::Unchanged
            }
        } else {
            self.last_probe_at = None;
            self.probe(true)
        }
    }

    /// Probes `IsSecureEventInputEnabled()` on the Main Thread (`force` bypasses the `250 ms` debounce).
    pub(crate) fn probe(&mut self, force: bool) -> SecureInputUpdate {
        if self.is_suppressed() {
            return SecureInputUpdate::Unchanged;
        }
        let now = Instant::now();
        if !force {
            if let Some(last) = self.last_probe_at {
                if now.saturating_duration_since(last) < SECURE_INPUT_DEBOUNCE {
                    return SecureInputUpdate::Unchanged;
                }
            }
        }
        self.last_probe_at = Some(now);

        let enabled = CarbonHotkeyManager::is_secure_input_enabled();
        if enabled && self.active && !force {
            return SecureInputUpdate::Unchanged;
        }
        self.observe(enabled, query_secure_input_pid_from_iokit)
    }

    fn observe(&mut self, enabled: bool, owner: impl FnOnce() -> Option<u32>) -> SecureInputUpdate {
        if !enabled {
            if self.active {
                self.active = false;
                self.culprit = None;
                return SecureInputUpdate::Deactivated;
            }
            return SecureInputUpdate::Unchanged;
        }

        // A transiently missing IOKit sample cannot establish a new identity.
        let reported = owner().or_else(|| self.culprit.as_ref().and_then(|c| c.pid));
        let previous = self.culprit.as_ref().filter(|c| c.pid == reported);
        // Do not blame a new process that inherited a stale PID during the same episode.
        if previous.is_some_and(|c| c.exited) {
            return SecureInputUpdate::Unchanged;
        }
        let culprit = resolve_secure_input_culprit(reported, previous);
        if previous == Some(&culprit) {
            return SecureInputUpdate::Unchanged;
        }
        self.active = true;
        self.culprit = Some(culprit.clone());
        SecureInputUpdate::Activated(culprit)
    }
}

fn read_dict_bool(dict: &CFDictionary, key_str: &str) -> Option<bool> {
    let key = CFString::from_str(key_str);
    // SAFETY: `dict` is a valid `CFDictionary` and `key` is a valid `CFString` pointer.
    let val = unsafe { dict.value(std::ptr::from_ref(&*key).cast::<c_void>()) };
    let nn = NonNull::new(val.cast_mut().cast::<CFType>())?;
    // SAFETY: `val` is borrowed from `dict` for the duration of this call.
    let borrowed: &CFType = unsafe { nn.as_ref() };
    borrowed.downcast_ref::<CFBoolean>().map(CFBoolean::as_bool)
}

fn read_dict_i64(dict: &CFDictionary, key_str: &str) -> Option<i64> {
    let key = CFString::from_str(key_str);
    // SAFETY: `dict` is a valid `CFDictionary` and `key` is a valid `CFString` pointer.
    let val = unsafe { dict.value(std::ptr::from_ref(&*key).cast::<c_void>()) };
    let nn = NonNull::new(val.cast_mut().cast::<CFType>())?;
    // SAFETY: `val` is borrowed from `dict` for the duration of this call.
    let borrowed: &CFType = unsafe { nn.as_ref() };
    let num = borrowed.downcast_ref::<CFNumber>()?;
    let mut out: i64 = 0;
    // SAFETY: `out` is aligned writable `i64` storage matching `CFNumberType::SInt64Type`.
    let ok = unsafe {
        num.value(
            CFNumberType::SInt64Type,
            std::ptr::from_mut(&mut out).cast(),
        )
    };
    ok.then_some(out)
}

fn query_secure_input_pid_from_iokit() -> Option<u32> {
    // SAFETY: `kIOMainPortDefault` is a static Mach port constant; wrapped in RAII `OwnedIoObject`.
    let root = OwnedIoObject::from_raw(IORegistryGetRootEntry(unsafe { kIOMainPortDefault }))?;
    let key = CFString::from_str("IOConsoleUsers");
    let prop: CFRetained<CFType> = {
        // SAFETY: `root` is a valid `io_registry_entry_t`; `IORegistryEntryCreateCFProperty` returns
        // an owned `CFRetained<CFType>` following the CoreFoundation Create Rule.
        unsafe { IORegistryEntryCreateCFProperty(root.raw(), Some(&key), None, 0) }?
    };
    let arr = prop.downcast::<CFArray>().ok()?;

    // SAFETY: `geteuid()` is a standard POSIX query with no preconditions.
    let my_uid = i64::from(unsafe { libc::geteuid() });
    let count = arr.count();
    let mut fallback_uid_pid: Option<u32> = None;

    for idx in 0..count {
        // SAFETY: `idx` is strictly within `0..arr.count()`.
        let ptr = unsafe { arr.value_at_index(idx) };
        let Some(nn) = NonNull::new(ptr.cast_mut().cast::<CFType>()) else {
            continue;
        };
        // SAFETY: `ptr` is borrowed from `arr`.
        let borrowed: &CFType = unsafe { nn.as_ref() };
        let Some(dict) = borrowed.downcast_ref::<CFDictionary>() else {
            continue;
        };
        let uid = read_dict_i64(dict, "kCGSSessionUserIDKey");
        if uid != Some(my_uid) {
            continue;
        }
        let pid_opt = read_dict_i64(dict, "kCGSSessionSecureInputPID")
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&p| p > 0);
        let on_console = read_dict_bool(dict, "kCGSSessionOnConsoleKey").unwrap_or(false);
        if on_console {
            return pid_opt;
        }
        if fallback_uid_pid.is_none() {
            fallback_uid_pid = pid_opt;
        }
    }
    fallback_uid_pid
}

fn resolve_process_name(pid: u32) -> Option<String> {
    let pid_i32 = libc::pid_t::try_from(pid).ok()?;
    if pid_i32 <= 0 {
        return None;
    }
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid_i32) {
        if let Some(name) = app.localizedName() {
            let s = name.to_string();
            if !s.trim().is_empty() {
                return Some(s);
            }
        }
    }
    let mut buf = [0u8; 64];
    // SAFETY: `proc_name` writes at most `buf.len()` NUL-terminated bytes into `buf`.
    let n = unsafe {
        libc::proc_name(
            pid_i32,
            buf.as_mut_ptr().cast::<c_void>(),
            u32::try_from(buf.len()).unwrap_or(64),
        )
    };
    if n > 0 {
        if let Ok(cstr) = CStr::from_bytes_until_nul(&buf) {
            let s = cstr.to_string_lossy().trim().to_owned();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn resolve_secure_input_culprit(
    pid: Option<u32>,
    previous: Option<&SecureInputCulprit>,
) -> SecureInputCulprit {
    use super::ffi::ProcessIdentity;
    let prior = previous.and_then(|owner| owner.start_time);
    let (start_time, exited) = match pid.and_then(super::ffi::process_identity) {
        Some(ProcessIdentity::Zombie) => (None, true),
        Some(ProcessIdentity::Live(start)) => (Some(start), prior.is_some_and(|old| old != start)),
        None => (None, pid.is_some_and(super::ffi::process_definitely_gone)),
    };
    let display_name = if exited {
        "app exited, save work and log out".to_owned()
    } else if let Some(id) = pid {
        resolve_process_name(id).unwrap_or_else(|| format!("PID {id}"))
    } else {
        "unknown app".to_owned()
    };
    SecureInputCulprit {
        pid,
        display_name,
        exited,
        start_time: start_time.or(prior),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn pid_reuse_after_missing_sample_keeps_the_exited_warning() {
        let mut tracker = SecureInputTracker::default();
        let pid = std::process::id();
        let _ = tracker.observe(true, || Some(pid));
        if let Some(owner) = tracker.culprit.as_mut() {
            owner.start_time = Some(1);
        }
        assert!(matches!(
            tracker.observe(true, || None),
            SecureInputUpdate::Activated(owner) if owner.exited
        ));
        assert_eq!(
            tracker.observe(true, || Some(pid)),
            SecureInputUpdate::Unchanged
        );
    }

    #[test]
    fn zombie_owner_does_not_appear_live() -> std::io::Result<()> {
        let mut child = Command::new("/usr/bin/true").spawn()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut owner = resolve_secure_input_culprit(Some(child.id()), None);
        while !owner.exited && Instant::now() < deadline {
            std::thread::yield_now();
            owner = resolve_secure_input_culprit(Some(child.id()), None);
        }
        assert!(child.wait()?.success());
        assert!(owner.exited);
        Ok(())
    }

    #[test]
    fn exited_owner_is_actionable_and_only_carbon_clears_warning() -> std::io::Result<()> {
        let mut tracker = SecureInputTracker::default();
        let mut child = Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let reported = child.id();
        assert!(
            matches!(tracker.observe(true,||Some(reported)), SecureInputUpdate::Activated(ref c) if !c.exited)
        );
        assert_eq!(
            tracker.observe(true, || Some(reported)),
            SecureInputUpdate::Unchanged
        );
        drop(child.stdin.take());
        assert!(child.wait()?.success());
        let stale = tracker.observe(true, || Some(reported));
        assert!(
            matches!(stale,SecureInputUpdate::Activated(ref owner) if owner.display_name.contains("exited") && owner.display_name.contains("log out")),
            "{stale:?}"
        );
        assert_eq!(tracker.observe(true, || None), SecureInputUpdate::Unchanged);
        assert_eq!(
            tracker.observe(true, || Some(reported)),
            SecureInputUpdate::Unchanged
        );
        assert!(
            matches!(tracker.observe(true,||Some(std::process::id())), SecureInputUpdate::Activated(owner) if owner.pid == Some(std::process::id()))
        );
        assert_eq!(
            tracker.observe(false, || panic!("must not query owner")),
            SecureInputUpdate::Deactivated
        );
        assert_eq!(
            tracker.observe(false, || None),
            SecureInputUpdate::Unchanged
        );
        Ok(())
    }
}
