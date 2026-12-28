#![allow(unsafe_code)]

//! Audited macOS Accessibility (`AXUIElement`), `CoreGraphics`, and parallel WAL recovery wrappers
//! (`TDD.md §7.3, §10.2`, `C1`, `C2`, `H4`, `H6`, `M4`, `L2`).
//!
//! Hard invariants enforced here:
//! - `AXUIElementSetMessagingTimeout(..., 1.0)` is applied to BOTH the system-wide element and
//!   every per-PID application element (`H4`).
//! - `CGWindowListCopyWindowInfo` reads strictly ONLY non-privileged metadata
//!   (`kCGWindowNumber`, `kCGWindowLayer`, and during startup/recovery fallback `kCGWindowOwnerPID`,
//!   `kCGWindowBounds`, `kCGWindowIsOnscreen` — decoded via `kCFNumberSInt64Type`, `H6`; NEVER
//!   `kCGWindowName` or `kCGWindowOwnerName`) so macOS Sequoia Screen Recording never triggers.
//! - Left-mouse button state uses thread-safe `CGEventSource::button_state`.
//! - Never enables manual accessibility attributes on target applications (`AGENTS.md §4`).

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use aero_classify::macos::{
    AxAttr, AxButtonState, AxNativeTabGroupFingerprint, MacosActivationPolicy, MacosAxSnapshot,
};
use aero_platform::{
    NativeWindowStateOp, PlatformError, PlatformWindowHandle, Point, PointerHit, RecoveryEntry,
    Rect, SimInstant, Size,
};
use objc2_application_services::{
    AXError, AXIsProcessTrusted, AXIsProcessTrustedWithOptions, AXUIElement, AXValue, AXValueType,
    kAXTrustedCheckOptionPrompt,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFNumberType, CFRetained, CFString, CFType,
    CGPoint, CGSize, Type as _, kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks,
};
use objc2_core_graphics::{
    CGAssociateMouseAndMouseCursorPosition, CGDirectDisplayID, CGDisplayBounds, CGError, CGEvent,
    CGEventSource, CGEventSourceStateID, CGGetActiveDisplayList, CGMouseButton,
    CGWarpMouseCursorPosition, CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID,
    kCGWindowLayer, kCGWindowNumber,
};

use crate::eui::{AxCallResult, AxErrorCode, AxFrameOps, EuiSessionState};
use crate::native::ffi::{_AXUIElementGetWindow, process_start_time_us};
use crate::recovery::{
    CgFallbackDecision, CgRecoveryWindow, MacOsRecoveryDecision, MacOsRecoveryMonitor,
    MacOsRecoveryOutcome, decide_cg_fallback_recovery, decide_macos_recovery_action,
};

/// Default per-app & system-wide AX messaging timeout (`1.0 s`, `TDD.md §7.3.3`, `H4`).
pub const AX_MESSAGING_TIMEOUT_SECS: f32 = 1.0;

/// Checks macOS Accessibility (`kTCCServiceAccessibility`) trust status (`TDD.md §7.3.4`, `H4`).
///
/// Pass `prompt = false` inside `--recover-only` and headless CI so no blocking TCC dialog appears.
#[must_use]
pub fn is_accessibility_trusted(prompt: bool) -> bool {
    if !prompt {
        // SAFETY: Read-only TCC query safe from any thread.
        return unsafe { AXIsProcessTrusted() };
    }
    // SAFETY: `kAXTrustedCheckOptionPrompt` is a static CFString key; constructing a 1-entry
    // `CFDictionary` with `CFBoolean::new(true)` follows Apple's `AXIsProcessTrustedWithOptions` API.
    unsafe {
        let key: *const c_void = std::ptr::from_ref(kAXTrustedCheckOptionPrompt).cast();
        let val: *const c_void = std::ptr::from_ref(CFBoolean::new(true)).cast();
        let mut keys = [key];
        let mut vals = [val];
        let dict = CFDictionary::new(
            None,
            keys.as_mut_ptr(),
            vals.as_mut_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        AXIsProcessTrustedWithOptions(dict.as_deref())
    }
}

/// Applies the `1.0 s` messaging timeout to the system-wide AX element at startup (`TDD.md §7.3.3`).
pub fn configure_system_wide_ax_timeout() {
    // SAFETY: `AXUIElementCreateSystemWide` + `set_messaging_timeout` are thread-safe ApplicationServices calls.
    unsafe {
        let sys = AXUIElement::new_system_wide();
        let _ = sys.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);
    }
}

/// Creates a per-PID `AXUIElement` application handle with the mandatory `1.0 s` timeout (`H4`).
#[must_use]
pub(crate) fn new_app_element_with_timeout(pid: u32) -> Option<CFRetained<AXUIElement>> {
    let pid_i32 = libc::pid_t::try_from(pid).ok()?;
    if pid_i32 <= 0 {
        return None;
    }
    // SAFETY: Creates a retained `AXUIElement` for `pid_i32` and sets its IPC timeout to `1.0 s`.
    unsafe {
        let app = AXUIElement::new_application(pid_i32);
        let _ = app.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);
        Some(app)
    }
}

/// `kAXErrorNoValue` (`-25212`) sentinel mapped into [`AxErrorCode::Failure`].
pub(crate) const AX_ERROR_NO_VALUE_CODE: i32 = -25212;

/// Maps Apple's `AXError` to [`AxErrorCode`] (`L2`).
#[must_use]
pub(crate) const fn map_ax_error(err: AXError) -> AxErrorCode {
    match err {
        AXError::Success => AxErrorCode::Success,
        AXError::InvalidUIElement => AxErrorCode::InvalidUIElement,
        AXError::CannotComplete => AxErrorCode::CannotComplete,
        AXError::AttributeUnsupported | AXError::NotImplemented => {
            AxErrorCode::AttributeUnsupported
        }
        AXError::APIDisabled => AxErrorCode::ApiDisabled,
        other => AxErrorCode::Failure(other.0),
    }
}

fn elapsed_us_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Off-Main OS hit-test at top-left screen coordinates `(x, y)` via
/// `AXUIElementCopyElementAtPosition(systemWide, x, y)` + `_AXUIElementGetWindow` (`C4`, `C6`).
///
/// Classifies `MenuBar` / Dock / `ControlCenter` / Spotlight / Notification Center / Desktop /
/// popovers without a real window ID as [`PointerHit::NonWindowUi`] so `focus-follows-mouse`
/// NEVER steals focus through system chrome or popovers!
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub(crate) fn ax_element_hit_test_at_point(point: Point) -> PointerHit {
    // SAFETY: `AXUIElementCreateSystemWide` is a thread-safe ApplicationServices call.
    let sys = unsafe { AXUIElement::new_system_wide() };
    let mut raw_elem: *const AXUIElement = std::ptr::null();
    // SAFETY: `sys` is a valid system-wide `AXUIElement` with `1.0 s` messaging timeout configured;
    // `raw_elem` receives a +1 retained `AXUIElement` on `AXError::Success`.
    let err = unsafe {
        sys.copy_element_at_position(point.x as f32, point.y as f32, NonNull::from(&mut raw_elem))
    };
    if err != AXError::Success {
        return PointerHit::NonWindowUi;
    }
    let Some(nn) = NonNull::new(raw_elem.cast_mut()) else {
        return PointerHit::NonWindowUi;
    };
    // SAFETY: `AXUIElementCopyElementAtPosition` follows the CoreFoundation Create/Copy Rule (+1 ref).
    let elem = unsafe { CFRetained::from_raw(nn) };
    if let Some(wid) = ax_window_id(&elem) {
        return PointerHit::OsWindow(PlatformWindowHandle(u64::from(wid)));
    }
    if let Ok(win_elem) = ax_copy_element_attr(&elem, "AXWindow").value {
        if let Some(wid) = ax_window_id(&win_elem) {
            return PointerHit::OsWindow(PlatformWindowHandle(u64::from(wid)));
        }
    }
    PointerHit::NonWindowUi
}

/// Queries `_AXUIElementGetWindow`, returning `None` on error or phantom `kCGNullWindowID (0)`.
#[must_use]
pub(crate) fn ax_window_id(elem: &AXUIElement) -> Option<u32> {
    let mut wid: u32 = 0;
    // SAFETY: `elem` is a valid retained `AXUIElement` reference; `wid` is aligned writable storage.
    let err = unsafe { _AXUIElementGetWindow(std::ptr::from_ref(elem), &raw mut wid) };
    (err == AXError::Success && wid != 0).then_some(wid)
}

/// Copies a single raw `CFType` AX attribute value, measuring elapsed microseconds (`L2`).
pub(crate) fn ax_copy_attr_raw(elem: &AXUIElement, attr: &str) -> AxCallResult<CFRetained<CFType>> {
    let started = Instant::now();
    let attr_cf = CFString::from_str(attr);
    let mut raw: *const CFType = std::ptr::null();
    // SAFETY: `elem` and `attr_cf` are valid CF objects; `raw` receives a +1 retained `CFType` on
    // `AXError::Success` which we immediately wrap in `CFRetained::from_raw`.
    let err = unsafe { elem.copy_attribute_value(&attr_cf, NonNull::from(&mut raw)) };
    let elapsed = elapsed_us_since(started);
    if err != AXError::Success {
        return AxCallResult::err(map_ax_error(err), elapsed);
    }
    let Some(nn) = NonNull::new(raw.cast_mut()) else {
        return AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), elapsed);
    };
    // SAFETY: `AXUIElementCopyAttributeValue` follows the CoreFoundation Create/Copy Rule (+1 ref).
    let retained = unsafe { CFRetained::from_raw(nn) };
    AxCallResult::ok(retained, elapsed)
}

pub(crate) fn ax_copy_string_attr(elem: &AXUIElement, attr: &str) -> AxCallResult<String> {
    let res = ax_copy_attr_raw(elem, attr);
    match res.value {
        Ok(cf) => match cf.downcast::<CFString>() {
            Ok(s) => AxCallResult::ok(s.to_string(), res.elapsed_us),
            Err(_) => {
                AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us)
            }
        },
        Err(code) => AxCallResult::err(code, res.elapsed_us),
    }
}

pub(crate) fn ax_copy_bool_attr(elem: &AXUIElement, attr: &str) -> AxCallResult<bool> {
    let res = ax_copy_attr_raw(elem, attr);
    match res.value {
        Ok(cf) => match cf.downcast::<CFBoolean>() {
            Ok(b) => AxCallResult::ok(b.as_bool(), res.elapsed_us),
            Err(_) => {
                AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us)
            }
        },
        Err(code) => AxCallResult::err(code, res.elapsed_us),
    }
}

pub(crate) fn ax_copy_element_attr(
    elem: &AXUIElement,
    attr: &str,
) -> AxCallResult<CFRetained<AXUIElement>> {
    let res = ax_copy_attr_raw(elem, attr);
    match res.value {
        Ok(cf) => match cf.downcast::<AXUIElement>() {
            Ok(el) => AxCallResult::ok(el, res.elapsed_us),
            Err(_) => {
                AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us)
            }
        },
        Err(code) => AxCallResult::err(code, res.elapsed_us),
    }
}

/// Reads `AXWindows` on an application element, preserving AX errors (e.g., hung `CannotComplete`
/// or `ApiDisabled`) so crash recovery never mistakes a hung app for closed windows (`C2`).
pub(crate) fn ax_copy_windows_result(
    app: &AXUIElement,
) -> Result<Vec<(u32, CFRetained<AXUIElement>)>, AxErrorCode> {
    let res = ax_copy_attr_raw(app, "AXWindows");
    let cf = match res.value {
        Ok(cf) => cf,
        Err(AxErrorCode::AttributeUnsupported | AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE)) => {
            return Ok(Vec::new());
        }
        Err(code) => return Err(code),
    };
    let Ok(arr) = cf.downcast::<CFArray>() else {
        return Ok(Vec::new());
    };
    let count = arr.count();
    let mut out = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for idx in 0..count {
        // SAFETY: `idx` is strictly within `0..arr.count()`; elements in `AXWindows` are CFType objects.
        let ptr = unsafe { arr.value_at_index(idx) };
        let Some(nn) = NonNull::new(ptr.cast_mut().cast::<CFType>()) else {
            continue;
        };
        // SAFETY: `ptr` is borrowed from `arr`; retain before downcasting to `AXUIElement`.
        let borrowed: &CFType = unsafe { nn.as_ref() };
        if let Some(win_ref) = borrowed.downcast_ref::<AXUIElement>() {
            if let Some(wid) = ax_window_id(win_ref) {
                let retained = win_ref.retain();
                out.push((wid, retained));
            }
        }
    }
    Ok(out)
}

/// Reads `AXWindows` on an application element, filtering out `cg_window_id == 0` phantom elements.
#[must_use]
pub(crate) fn ax_copy_windows(app: &AXUIElement) -> Vec<(u32, CFRetained<AXUIElement>)> {
    ax_copy_windows_result(app).unwrap_or_default()
}

/// Reads `AXFocusedWindow`'s `CGWindowID` from an application element (`MacosAxSnapshot`).
#[must_use]
pub(crate) fn ax_copy_focused_window_id(app: &AXUIElement) -> AxAttr<u32> {
    let res = ax_copy_element_attr(app, "AXFocusedWindow");
    match res.value {
        Ok(win) => match ax_window_id(&win) {
            Some(wid) => AxAttr::Present(wid),
            None => AxAttr::Missing,
        },
        Err(AxErrorCode::CannotComplete) => AxAttr::TimedOut,
        Err(_) => AxAttr::Missing,
    }
}

fn to_ax_attr<T>(res: AxCallResult<T>) -> AxAttr<T> {
    match res.value {
        Ok(v) => AxAttr::Present(v),
        Err(AxErrorCode::CannotComplete) => AxAttr::TimedOut,
        Err(_) => AxAttr::Missing,
    }
}

fn read_button_state(win: &AXUIElement, attr: &str) -> AxButtonState {
    let btn_res = ax_copy_element_attr(win, attr);
    match btn_res.value {
        Ok(btn) => AxButtonState::Present {
            enabled: to_ax_attr(ax_copy_bool_attr(&btn, "AXEnabled")),
        },
        Err(AxErrorCode::CannotComplete) => AxButtonState::TimedOut,
        Err(_) => AxButtonState::Missing,
    }
}

/// Builds a full [`MacosAxSnapshot`] + optional [`AxNativeTabGroupFingerprint`] for classification
/// (`TDD.md §7.3.1–§7.3.2`).
#[must_use]
pub(crate) fn ax_read_window_snapshot(
    app: &AXUIElement,
    win: &AXUIElement,
    wid: u32,
    bundle_id: Option<&str>,
    activation_policy: MacosActivationPolicy,
) -> (MacosAxSnapshot, Option<AxNativeTabGroupFingerprint>) {
    let subrole = to_ax_attr(ax_copy_string_attr(win, "AXSubrole"));
    let identifier = to_ax_attr(ax_copy_string_attr(win, "AXIdentifier"));
    let title = to_ax_attr(ax_copy_string_attr(win, "AXTitle"));
    let is_focused = to_ax_attr(ax_copy_bool_attr(win, "AXFocused"));
    let is_main = to_ax_attr(ax_copy_bool_attr(win, "AXMain"));
    let is_fullscreen = to_ax_attr(ax_copy_bool_attr(win, "AXFullScreen"));
    let is_minimized = to_ax_attr(ax_copy_bool_attr(win, "AXMinimized"));
    let close_button = read_button_state(win, "AXCloseButton");
    let fullscreen_button = read_button_state(win, "AXFullScreenButton");
    let zoom_button = read_button_state(win, "AXZoomButton");
    let minimize_button = read_button_state(win, "AXMinimizeButton");
    let app_focused_window_id = ax_copy_focused_window_id(app);

    let tab_fp = match &subrole {
        AxAttr::Present(sr) => Some(AxNativeTabGroupFingerprint {
            ax_subrole: sr.clone(),
            has_close_button: matches!(close_button, AxButtonState::Present { .. }),
            has_fullscreen_button: matches!(fullscreen_button, AxButtonState::Present { .. }),
            has_minimize_button: matches!(minimize_button, AxButtonState::Present { .. }),
        }),
        _ => None,
    };

    let snapshot = MacosAxSnapshot {
        bundle_id: bundle_id.map(str::to_owned),
        activation_policy,
        window_level: None,
        cg_window_id: wid,
        app_focused_window_id,
        subrole,
        identifier,
        title,
        is_focused,
        is_main,
        is_fullscreen,
        is_minimized,
        close_button,
        fullscreen_button,
        zoom_button,
        minimize_button,
    };
    (snapshot, tab_fp)
}

#[must_use]
#[allow(clippy::cast_possible_truncation)]
fn round_f64_to_i32(v: f64) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    v.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Reads `AXPosition` with defensive `AXValueGetType` + `AXValueGetValue` checks (`C1`, `L2`).
pub(crate) fn ax_get_position(win: &AXUIElement) -> AxCallResult<Point> {
    let res = ax_copy_attr_raw(win, "AXPosition");
    let cf = match res.value {
        Ok(cf) => cf,
        Err(code) => return AxCallResult::err(code, res.elapsed_us),
    };
    let Ok(ax_val) = cf.downcast::<AXValue>() else {
        return AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us);
    };
    // SAFETY: Verifies exact `AXValueType::CGPoint` before writing into `CGPoint` storage (`L2`).
    let ok = unsafe {
        if ax_val.r#type() != AXValueType::CGPoint {
            return AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us);
        }
        let mut pt = CGPoint::new(0.0, 0.0);
        let ptr = NonNull::from(&mut pt).cast::<c_void>();
        if ax_val.value(AXValueType::CGPoint, ptr) {
            Some(Point::new(round_f64_to_i32(pt.x), round_f64_to_i32(pt.y)))
        } else {
            None
        }
    };
    match ok {
        Some(p) => AxCallResult::ok(p, res.elapsed_us),
        None => AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us),
    }
}

/// Reads `AXSize` with defensive `AXValueGetType` + `AXValueGetValue` checks (`C1`, `L2`).
pub(crate) fn ax_get_size(win: &AXUIElement) -> AxCallResult<Size> {
    let res = ax_copy_attr_raw(win, "AXSize");
    let cf = match res.value {
        Ok(cf) => cf,
        Err(code) => return AxCallResult::err(code, res.elapsed_us),
    };
    let Ok(ax_val) = cf.downcast::<AXValue>() else {
        return AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us);
    };
    // SAFETY: Verifies exact `AXValueType::CGSize` before writing into `CGSize` storage (`L2`).
    let ok = unsafe {
        if ax_val.r#type() != AXValueType::CGSize {
            return AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us);
        }
        let mut sz = CGSize::new(0.0, 0.0);
        let ptr = NonNull::from(&mut sz).cast::<c_void>();
        if ax_val.value(AXValueType::CGSize, ptr) {
            Some(Size::new(
                round_f64_to_i32(sz.width).max(0),
                round_f64_to_i32(sz.height).max(0),
            ))
        } else {
            None
        }
    };
    match ok {
        Some(s) => AxCallResult::ok(s, res.elapsed_us),
        None => AxCallResult::err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE), res.elapsed_us),
    }
}

/// Reads combined `(AXPosition, AXSize)` as a `Rect`.
pub(crate) fn ax_get_frame(win: &AXUIElement) -> AxCallResult<Rect> {
    let pos = ax_get_position(win);
    let p = match pos.value {
        Ok(p) => p,
        Err(code) => return AxCallResult::err(code, pos.elapsed_us),
    };
    let sz = ax_get_size(win);
    let total_us = pos.elapsed_us.saturating_add(sz.elapsed_us);
    match sz.value {
        Ok(s) => AxCallResult::ok(Rect::new(p.x, p.y, s.width, s.height), total_us),
        Err(code) => AxCallResult::err(code, total_us),
    }
}

/// Sets `AXPosition` on a window element.
pub(crate) fn ax_set_position(win: &AXUIElement, origin: Point) -> AxCallResult<()> {
    let started = Instant::now();
    let mut pt = CGPoint::new(f64::from(origin.x), f64::from(origin.y));
    // SAFETY: `pt` is valid `CGPoint` storage; `AXValue::new` copies `pt` into a retained `AXValue`.
    let ax_val = unsafe { AXValue::new(AXValueType::CGPoint, NonNull::from(&mut pt).cast()) };
    let Some(val) = ax_val else {
        return AxCallResult::err(AxErrorCode::Failure(-25200), elapsed_us_since(started));
    };
    let attr = CFString::from_str("AXPosition");
    // SAFETY: Valid `AXUIElement`, `CFString`, and `AXValue` references.
    let err = unsafe { win.set_attribute_value(&attr, val.as_ref()) };
    let elapsed = elapsed_us_since(started);
    if err == AXError::Success {
        AxCallResult::ok((), elapsed)
    } else {
        AxCallResult::err(map_ax_error(err), elapsed)
    }
}

/// Sets `AXSize` on a window element.
pub(crate) fn ax_set_size(win: &AXUIElement, size: Size) -> AxCallResult<()> {
    let started = Instant::now();
    let mut sz = CGSize::new(f64::from(size.width.max(1)), f64::from(size.height.max(1)));
    // SAFETY: `sz` is valid `CGSize` storage; `AXValue::new` copies `sz` into a retained `AXValue`.
    let ax_val = unsafe { AXValue::new(AXValueType::CGSize, NonNull::from(&mut sz).cast()) };
    let Some(val) = ax_val else {
        return AxCallResult::err(AxErrorCode::Failure(-25200), elapsed_us_since(started));
    };
    let attr = CFString::from_str("AXSize");
    // SAFETY: Valid `AXUIElement`, `CFString`, and `AXValue` references.
    let err = unsafe { win.set_attribute_value(&attr, val.as_ref()) };
    let elapsed = elapsed_us_since(started);
    if err == AXError::Success {
        AxCallResult::ok((), elapsed)
    } else {
        AxCallResult::err(map_ax_error(err), elapsed)
    }
}

/// Reads `AXEnhancedUserInterface` on an application element (`TDD.md §7.3.3`).
pub(crate) fn ax_get_eui(app: &AXUIElement) -> AxCallResult<bool> {
    ax_copy_bool_attr(app, "AXEnhancedUserInterface")
}

/// Sets `AXEnhancedUserInterface` on an application element (`TDD.md §7.3.3`).
pub(crate) fn ax_set_eui(app: &AXUIElement, enabled: bool) -> AxCallResult<()> {
    let started = Instant::now();
    let attr = CFString::from_str("AXEnhancedUserInterface");
    let val = CFBoolean::new(enabled);
    // SAFETY: Valid `AXUIElement`, `CFString`, and static `CFBoolean` references.
    let err = unsafe { app.set_attribute_value(&attr, val.as_ref()) };
    let elapsed = elapsed_us_since(started);
    if err == AXError::Success {
        AxCallResult::ok((), elapsed)
    } else {
        AxCallResult::err(map_ax_error(err), elapsed)
    }
}

/// Sets `AXMain = true` and performs `AXRaise` on a window element (`TDD.md §7.3.4`).
pub(crate) fn ax_raise_and_make_main(win: &AXUIElement) -> AxCallResult<()> {
    let started = Instant::now();
    let main_attr = CFString::from_str("AXMain");
    let raise_act = CFString::from_str("AXRaise");
    // SAFETY: Valid `AXUIElement`, `CFString`, and static `CFBoolean` references.
    let main_err = unsafe { win.set_attribute_value(&main_attr, CFBoolean::new(true).as_ref()) };
    if main_err == AXError::InvalidUIElement || main_err == AXError::CannotComplete {
        return AxCallResult::err(map_ax_error(main_err), elapsed_us_since(started));
    }
    // SAFETY: Valid `AXUIElement` and `CFString` action name.
    let raise_err = unsafe { win.perform_action(&raise_act) };
    let elapsed = elapsed_us_since(started);
    if raise_err == AXError::Success || main_err == AXError::Success {
        AxCallResult::ok((), elapsed)
    } else {
        AxCallResult::err(map_ax_error(raise_err), elapsed)
    }
}

/// Sets or toggles `AXFullScreen` or sets `AXMinimized = true` on a window element, reading the
/// live AX attribute first so `--fail-if-noop` and `Toggle` are exact (`C5`).
pub(crate) fn ax_set_native_window_state(
    win: &AXUIElement,
    op: NativeWindowStateOp,
) -> AxCallResult<(bool, bool)> {
    match op {
        NativeWindowStateOp::SetFullscreen(desired) => {
            let cur_res = ax_copy_bool_attr(win, "AXFullScreen");
            let current = match cur_res.value {
                Ok(v) => v,
                Err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE)) => false,
                Err(code) => return AxCallResult::err(code, cur_res.elapsed_us),
            };
            let target = desired.unwrap_or(!current);
            if target == current {
                return AxCallResult::ok((false, current), cur_res.elapsed_us);
            }
            let started = Instant::now();
            let attr = CFString::from_str("AXFullScreen");
            let val = CFBoolean::new(target);
            // SAFETY: Valid `AXUIElement`, `CFString`, and static `CFBoolean` references.
            let err = unsafe { win.set_attribute_value(&attr, val.as_ref()) };
            let total_us = cur_res.elapsed_us.saturating_add(elapsed_us_since(started));
            if err == AXError::Success {
                AxCallResult::ok((true, target), total_us)
            } else {
                AxCallResult::err(map_ax_error(err), total_us)
            }
        }
        NativeWindowStateOp::Minimize => {
            let cur_res = ax_copy_bool_attr(win, "AXMinimized");
            let current = match cur_res.value {
                Ok(v) => v,
                Err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE)) => false,
                Err(code) => return AxCallResult::err(code, cur_res.elapsed_us),
            };
            if current {
                return AxCallResult::ok((false, true), cur_res.elapsed_us);
            }
            let started = Instant::now();
            let attr = CFString::from_str("AXMinimized");
            let val = CFBoolean::new(true);
            // SAFETY: Valid `AXUIElement`, `CFString`, and static `CFBoolean` references.
            let err = unsafe { win.set_attribute_value(&attr, val.as_ref()) };
            let total_us = cur_res.elapsed_us.saturating_add(elapsed_us_since(started));
            if err == AXError::Success {
                AxCallResult::ok((true, true), total_us)
            } else {
                AxCallResult::err(map_ax_error(err), total_us)
            }
        }
    }
}

/// Manager-owned minimization requires a strict pre-read and a verified transition.
pub(crate) fn manager_minimize(win: &AXUIElement, desired: bool) -> bool {
    let Ok(before) = ax_copy_bool_attr(win, "AXMinimized").value else {
        return false;
    };
    if before == desired {
        return !desired;
    }
    let attr = CFString::from_str("AXMinimized");
    let value = CFBoolean::new(desired);
    // SAFETY: The owning per-PID AX or fresh recovery worker holds the live window,
    // string and boolean through this synchronous call. No callbacks or borrowed
    // pointers escape. Reject AX errors and verify the resulting attribute.
    let result = unsafe { win.set_attribute_value(&attr, value.as_ref()) };
    if result != AXError::Success {
        eprintln!("manager minimize AX write failed: {result:?}");
        return false;
    }
    // AppKit can acknowledge the write before its Dock animation has
    // changed AXMinimized. Never repeat the write or pump the worker run loop.
    let until = Instant::now() + Duration::from_millis(600);
    let (_guard, tick) = std::sync::mpsc::sync_channel::<()>(0);
    loop {
        if ax_copy_bool_attr(win, "AXMinimized").value == Ok(desired) {
            return true;
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = tick.recv_timeout(remaining.min(Duration::from_millis(12)));
        if Instant::now() >= until {
            break;
        }
    }
    eprintln!("manager minimize AX readback timed out (desired={desired})");
    false
}

/// Presses `AXCloseButton` on a window element (`TDD.md §6.2.2`, `C1`).
pub(crate) fn ax_press_close_button(win: &AXUIElement) -> AxCallResult<bool> {
    let btn_res = ax_copy_element_attr(win, "AXCloseButton");
    let btn = match btn_res.value {
        Ok(b) => b,
        Err(code) => return AxCallResult::err(code, btn_res.elapsed_us),
    };
    let started = Instant::now();
    let press_act = CFString::from_str("AXPress");
    // SAFETY: Valid button `AXUIElement` and `AXPress` action string.
    let err = unsafe { btn.perform_action(&press_act) };
    let total_us = btn_res.elapsed_us.saturating_add(elapsed_us_since(started));
    if err == AXError::Success {
        AxCallResult::ok(true, total_us)
    } else {
        AxCallResult::err(map_ax_error(err), total_us)
    }
}

/// Fetches live `AXTitle` on a window element.
pub(crate) fn ax_fetch_title(win: &AXUIElement) -> AxCallResult<Option<String>> {
    let res = ax_copy_string_attr(win, "AXTitle");
    match res.value {
        Ok(s) => AxCallResult::ok(Some(s), res.elapsed_us),
        Err(AxErrorCode::Failure(AX_ERROR_NO_VALUE_CODE) | AxErrorCode::AttributeUnsupported) => {
            AxCallResult::ok(None, res.elapsed_us)
        }
        Err(code) => AxCallResult::err(code, res.elapsed_us),
    }
}

/// Formats sanitized diagnostic attributes for `aerogrid debug-windows`.
pub(crate) fn ax_dump_debug_info(win: &AXUIElement, pid: u32, wid: u32) -> AxCallResult<String> {
    let started = Instant::now();
    let subrole = ax_copy_string_attr(win, "AXSubrole").value.ok();
    let identifier = ax_copy_string_attr(win, "AXIdentifier").value.ok();
    let title = ax_copy_string_attr(win, "AXTitle").value.ok();
    let frame = ax_get_frame(win).value.ok();
    let fs = ax_copy_bool_attr(win, "AXFullScreen").value.ok();
    let min = ax_copy_bool_attr(win, "AXMinimized").value.ok();
    let info = format!(
        "pid={pid} cg_window_id={wid} subrole={subrole:?} identifier={identifier:?} title={title:?} frame={frame:?} fullscreen={fs:?} minimized={min:?}"
    );
    AxCallResult::ok(info, elapsed_us_since(started))
}

// --- CoreGraphics Helpers (Zero Screen Recording Nag, `TDD.md §7.3.1`, `H6`) ---

/// Returns strictly `(cg_window_id, kCGWindowLayer)` tuples for onscreen windows.
///
/// Decodes both `CFNumber` values using `kCFNumberSInt64Type` (`H6`) so unsigned window IDs
/// `> i32::MAX` and negative desktop layers never overflow or corrupt.
#[must_use]
pub fn cg_window_layer_snapshot() -> Vec<(u32, i32)> {
    let opts = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    window_layers(opts).unwrap_or_default()
}

/// An AX omission alone cannot distinguish a closed window from an incomplete AX list.
/// Require a complete, nonempty `WindowServer` inventory including offscreen windows.
#[must_use]
pub fn window_definitely_absent(handle: PlatformWindowHandle) -> bool {
    window_layers(CGWindowListOption::OptionAll)
        .is_some_and(|all| !all.is_empty() && all.iter().all(|&(id, _)| u64::from(id) != handle.0))
}

fn window_layers(opts: CGWindowListOption) -> Option<Vec<(u32, i32)>> {
    let arr = CGWindowListCopyWindowInfo(opts, kCGNullWindowID)?;
    let count = arr.count();
    let mut out = Vec::with_capacity(usize::try_from(count).unwrap_or(0));

    // SAFETY: `kCGWindowNumber` and `kCGWindowLayer` are static CoreGraphics CFString keys.
    let (key_num, key_layer): (*const c_void, *const c_void) = unsafe {
        (
            std::ptr::from_ref(kCGWindowNumber).cast(),
            std::ptr::from_ref(kCGWindowLayer).cast(),
        )
    };

    let mut parsed_entries = 0usize;
    for idx in 0..count {
        // SAFETY: `idx` is within `0..arr.count()`; each element is a `CFDictionary`.
        let elem_ptr = unsafe { arr.value_at_index(idx) };
        let Some(nn) = NonNull::new(elem_ptr.cast_mut().cast::<CFType>()) else {
            continue;
        };
        // SAFETY: Borrowed from retained `arr` for the duration of this loop iteration.
        let Some(dict) = (unsafe { nn.as_ref() }).downcast_ref::<CFDictionary>() else {
            continue;
        };
        let Some(wid_i64) = cf_dict_get_i64(dict, key_num) else {
            continue;
        };
        let Some(layer_i64) = cf_dict_get_i64(dict, key_layer) else {
            continue;
        };
        if let Ok(wid) = u32::try_from(wid_i64) {
            parsed_entries += 1;
            if wid != 0 {
                let layer = i32::try_from(layer_i64).unwrap_or(if layer_i64 < 0 {
                    i32::MIN
                } else {
                    i32::MAX
                });
                out.push((wid, layer));
            }
        }
    }
    if opts == CGWindowListOption::OptionAll && parsed_entries != usize::try_from(count).ok()? {
        return None;
    }
    Some(out)
}

struct CgRecoverySnapshot {
    complete: bool,
    /// `Some(win)` when metadata decoded cleanly; `None` when `wid` was present in `WindowServer`
    /// but its PID/bounds failed to decode (fail-closed, never treated as absent).
    windows: HashMap<u32, Option<CgRecoveryWindow>>,
}

#[allow(clippy::cast_possible_truncation)]
fn cg_rect_to_rect(cg: objc2_core_foundation::CGRect) -> Option<Rect> {
    if !cg.origin.x.is_finite()
        || !cg.origin.y.is_finite()
        || !cg.size.width.is_finite()
        || !cg.size.height.is_finite()
    {
        return None;
    }
    let to_i32 = |v: f64| -> Option<i32> {
        let r = v.round();
        if r < f64::from(i32::MIN) || r > f64::from(i32::MAX) {
            None
        } else {
            Some(r as i32)
        }
    };
    Some(Rect::new(
        to_i32(cg.origin.x)?,
        to_i32(cg.origin.y)?,
        to_i32(cg.size.width)?,
        to_i32(cg.size.height)?,
    ))
}

fn cf_dict_get_bool(dict: &CFDictionary, key: *const c_void) -> bool {
    // SAFETY: `dict` is valid; `key` is a static `CFString` pointer.
    let val_ptr = unsafe { dict.value(key) };
    let Some(nn) = NonNull::new(val_ptr.cast_mut().cast::<CFType>()) else {
        return false;
    };
    // SAFETY: Borrowed from `dict`; checked via `downcast_ref::<CFBoolean>()`.
    (unsafe { nn.as_ref() })
        .downcast_ref::<CFBoolean>()
        .is_some_and(CFBoolean::value)
}

/// Captures a non-privileged `CGWindowListOption::OptionAll` snapshot for crash-recovery fallback
/// when `AXWindows` omits a window or returns an error (`TDD.md §7.3.1, §10.2`).
///
/// Strictly reads ONLY `kCGWindowNumber`, `kCGWindowOwnerPID`, `kCGWindowBounds`, and optional
/// `kCGWindowIsOnscreen` — NEVER `kCGWindowName` or `kCGWindowOwnerName`.
fn cg_recovery_window_snapshot() -> CgRecoverySnapshot {
    use objc2_core_graphics::{
        CGRectMakeWithDictionaryRepresentation, kCGWindowBounds, kCGWindowIsOnscreen,
        kCGWindowOwnerPID,
    };

    let Some(arr) = CGWindowListCopyWindowInfo(CGWindowListOption::OptionAll, kCGNullWindowID)
    else {
        return CgRecoverySnapshot {
            complete: false,
            windows: HashMap::new(),
        };
    };
    let count = arr.count();
    if count <= 0 {
        return CgRecoverySnapshot {
            complete: false,
            windows: HashMap::new(),
        };
    }

    let mut complete = true;
    let mut windows = HashMap::with_capacity(usize::try_from(count).unwrap_or(0));

    let (key_num, key_pid, key_bounds, key_onscreen): (
        *const c_void,
        *const c_void,
        *const c_void,
        *const c_void,
    ) =
        // SAFETY: All four `kCGWindow*` symbols are static CoreGraphics CFString keys.
        unsafe {
            (
                std::ptr::from_ref(kCGWindowNumber).cast(),
                std::ptr::from_ref(kCGWindowOwnerPID).cast(),
                std::ptr::from_ref(kCGWindowBounds).cast(),
                std::ptr::from_ref(kCGWindowIsOnscreen).cast(),
            )
        };

    for idx in 0..count {
        // SAFETY: `idx` is within `0..arr.count()`; borrowed for this iteration only.
        let elem_ptr = unsafe { arr.value_at_index(idx) };
        let Some(nn) = NonNull::new(elem_ptr.cast_mut().cast::<CFType>()) else {
            complete = false;
            continue;
        };
        // SAFETY: Borrowed from retained `arr`; type-checked via `downcast_ref::<CFDictionary>()`.
        let Some(dict) = (unsafe { nn.as_ref() }).downcast_ref::<CFDictionary>() else {
            complete = false;
            continue;
        };
        let Some(wid) = cf_dict_get_i64(dict, key_num).and_then(|v| u32::try_from(v).ok()) else {
            complete = false;
            continue;
        };
        if wid == 0 {
            continue;
        }
        let pid = cf_dict_get_i64(dict, key_pid)
            .filter(|&v| v > 0)
            .and_then(|v| u32::try_from(v).ok());
        // SAFETY: `dict` is valid; `key_bounds` is a static CFString key; `rect` is stack-owned.
        let bounds_rect = unsafe {
            dict.value(key_bounds)
                .cast::<CFType>()
                .as_ref()
                .and_then(|v| v.downcast_ref::<CFDictionary>())
                .and_then(|bounds_dict| {
                    let mut rect = objc2_core_foundation::CGRect::default();
                    CGRectMakeWithDictionaryRepresentation(Some(bounds_dict), &raw mut rect)
                        .then_some(rect)
                })
                .and_then(cg_rect_to_rect)
        };
        if let (Some(pid), Some(frame)) = (pid, bounds_rect) {
            let is_onscreen = cf_dict_get_bool(dict, key_onscreen);
            windows.insert(
                wid,
                Some(CgRecoveryWindow {
                    pid,
                    frame,
                    is_onscreen,
                }),
            );
        } else {
            // Decoded `wid` is recorded as `None` (fails closed for this `wid`) without poisoning
            // `complete` for unrelated closed windows (`Gate 2 H1`).
            windows.insert(wid, None);
        }
    }

    CgRecoverySnapshot { complete, windows }
}

fn apply_cg_recovery_fallback(
    entry: &RecoveryEntry,
    pid: u32,
    monitors: &[MacOsRecoveryMonitor],
    cg_snapshot: &mut Option<CgRecoverySnapshot>,
    out: &mut MacOsRecoveryOutcome,
) {
    let Some(wid) = u32::try_from(entry.handle.0).ok() else {
        out.failed += 1;
        return;
    };
    let fresh_start = process_start_time_us(pid);
    if fresh_start.is_none() && !super::ffi::process_definitely_gone(pid) {
        out.failed += 1;
        return;
    }
    let snap = cg_snapshot.get_or_insert_with(cg_recovery_window_snapshot);
    let decision = match snap.windows.get(&wid) {
        Some(Some(cg)) => {
            decide_cg_fallback_recovery(entry, fresh_start, Some(*cg), snap.complete, monitors)
        }
        Some(None) => CgFallbackDecision::Failed,
        None => decide_cg_fallback_recovery(entry, fresh_start, None, snap.complete, monitors),
    };
    match decision {
        CgFallbackDecision::Absent => {}
        CgFallbackDecision::StaleProcessOrOwner => out.skipped_stale_pid += 1,
        CgFallbackDecision::AlreadyVisible => out.skipped_visible += 1,
        CgFallbackDecision::Failed => out.failed += 1,
    }
}

/// One startup-only snapshot of the Settings window, in Quartz points.
pub(super) fn settings_bounds(pid: i32) -> Option<objc2_core_foundation::CGRect> {
    use objc2_core_graphics::{
        CGRectMakeWithDictionaryRepresentation, kCGWindowBounds, kCGWindowOwnerPID,
    };
    let windows = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    )?;
    for i in 0..windows.count() {
        // SAFETY: On the startup main thread, the retained immutable snapshot owns
        // all indexed dictionaries and values. Static CG keys, checked CF types,
        // no callbacks, and a stack output used only on successful conversion.
        unsafe {
            let item = windows.value_at_index(i).cast::<CFType>().as_ref()?;
            let dict = item.downcast_ref::<CFDictionary>()?;
            if cf_dict_get_i64(dict, std::ptr::from_ref(kCGWindowOwnerPID).cast())
                != Some(i64::from(pid))
                || cf_dict_get_i64(dict, std::ptr::from_ref(kCGWindowLayer).cast()) != Some(0)
            {
                continue;
            }
            let bounds = dict
                .value(std::ptr::from_ref(kCGWindowBounds).cast())
                .cast::<CFType>()
                .as_ref()?;
            let mut rect = objc2_core_foundation::CGRect::default();
            if CGRectMakeWithDictionaryRepresentation(
                bounds.downcast_ref::<CFDictionary>(),
                &raw mut rect,
            ) && rect.size.width >= 480.0
                && rect.size.height >= 320.0
            {
                return Some(rect);
            }
        }
    }
    None
}

fn cf_dict_get_i64(dict: &CFDictionary, key: *const c_void) -> Option<i64> {
    // SAFETY: `dict` is valid; `key` is a static `CFString` pointer.
    let val_ptr = unsafe { dict.value(key) };
    let nn = NonNull::new(val_ptr.cast_mut().cast::<CFType>())?;
    // SAFETY: Borrowed from `dict`; checked via `downcast_ref::<CFNumber>()`.
    let num = (unsafe { nn.as_ref() }).downcast_ref::<CFNumber>()?;
    let mut out: i64 = 0;
    // SAFETY: `SInt64Type` writes exactly one `i64` into aligned `out` storage (`H6`).
    let ok = unsafe { num.value(CFNumberType::SInt64Type, (&raw mut out).cast()) };
    ok.then_some(out)
}

/// Thread-safe left mouse button query (`CGEventSourceButtonState`, `AGENTS.md §4`).
#[must_use]
pub fn is_left_mouse_button_down() -> bool {
    CGEventSource::button_state(
        CGEventSourceStateID::CombinedSessionState,
        CGMouseButton::Left,
    )
}

/// Warps pointer via `CGWarpMouseCursorPosition` and re-associates mouse motion immediately so
/// `CoreGraphics` does not impose its 250 ms post-warp suppression delay.
pub fn cg_warp_pointer(point: Point) {
    let pt = CGPoint::new(f64::from(point.x), f64::from(point.y));
    let _ = CGWarpMouseCursorPosition(pt);
    let _ = CGAssociateMouseAndMouseCursorPosition(true);
}

/// Queries current top-left global pointer position via `CoreGraphics` (`CGEventCreate(NULL)`).
pub fn cg_query_pointer_position() -> Result<Point, PlatformError> {
    let Some(ev) = CGEvent::new(None) else {
        return Err(PlatformError::OsError(
            "CGEventCreate(NULL) returned null while querying pointer position".to_owned(),
        ));
    };
    let pt = CGEvent::location(Some(&ev));
    Ok(Point::new(round_f64_to_i32(pt.x), round_f64_to_i32(pt.y)))
}

/// Queries live raw `CoreGraphics` display bounds (`is_visible_work_area = false`, subtracting the
/// `40 pt` notch/menu-bar fallback inset in `MacOsRecoveryMonitor::usable_work_area`, `M4`).
#[must_use]
pub fn cg_fallback_recovery_monitors() -> Vec<MacOsRecoveryMonitor> {
    let mut ids: [CGDirectDisplayID; 32] = [0; 32];
    let mut count: u32 = 0;
    // SAFETY: `ids` holds 32 `CGDirectDisplayID` entries; `count` receives the populated length.
    let err = unsafe { CGGetActiveDisplayList(32, ids.as_mut_ptr(), &raw mut count) };
    if err != CGError::Success {
        return Vec::new();
    }
    let n = usize::try_from(count).unwrap_or(0).min(ids.len());
    let mut out = Vec::with_capacity(n);
    for &did in &ids[..n] {
        let bounds = CGDisplayBounds(did);
        let rect = Rect::new(
            round_f64_to_i32(bounds.origin.x),
            round_f64_to_i32(bounds.origin.y),
            round_f64_to_i32(bounds.size.width).max(0),
            round_f64_to_i32(bounds.size.height).max(0),
        );
        out.push(MacOsRecoveryMonitor {
            display_id: did.to_string(),
            rect,
            is_visible_work_area: false,
        });
    }
    out
}

// --- Shared Parallel Per-PID Recovery Routine (`C1`, `H4`, `M1`, `M4`) ---

struct FreshRecoveryAxOps<'a> {
    app: &'a AXUIElement,
    windows: &'a HashMap<u32, CFRetained<AXUIElement>>,
}

impl AxFrameOps for FreshRecoveryAxOps<'_> {
    fn get_enhanced_user_interface(&mut self) -> AxCallResult<bool> {
        ax_get_eui(self.app)
    }

    fn set_enhanced_user_interface(&mut self, enabled: bool) -> AxCallResult<()> {
        ax_set_eui(self.app, enabled)
    }

    fn set_window_size(&mut self, handle: PlatformWindowHandle, size: Size) -> AxCallResult<()> {
        let Some(win) = u32::try_from(handle.0)
            .ok()
            .and_then(|w| self.windows.get(&w))
        else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_set_size(win, size)
    }

    fn set_window_position(
        &mut self,
        handle: PlatformWindowHandle,
        origin: Point,
    ) -> AxCallResult<()> {
        let Some(win) = u32::try_from(handle.0)
            .ok()
            .and_then(|w| self.windows.get(&w))
        else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_set_position(win, origin)
    }

    fn get_window_frame(&mut self, handle: PlatformWindowHandle) -> AxCallResult<Rect> {
        let Some(win) = u32::try_from(handle.0)
            .ok()
            .and_then(|w| self.windows.get(&w))
        else {
            return AxCallResult::err(AxErrorCode::InvalidUIElement, 0);
        };
        ax_get_frame(win)
    }
}

/// Executes parallel per-PID idempotent read-before-restore recovery across all WAL/shutdown
/// entries using fresh `AXUIElementCreateApplication(pid)` handles (`1.0 s` timeout) so one hung
/// app never stalls recovery of healthy apps and cross-thread `thread_local!` caches are never
/// read (`C1`, `H4`, `M1`, `M4`).
#[must_use]
pub fn recover_macos_entries_parallel(
    entries: &[RecoveryEntry],
    monitors: &[MacOsRecoveryMonitor],
    timeout: Duration,
) -> MacOsRecoveryOutcome {
    if entries.is_empty() {
        return MacOsRecoveryOutcome::default();
    }
    if !monitors
        .iter()
        .any(|m| m.rect.width > 0 && m.rect.height > 0)
    {
        return MacOsRecoveryOutcome {
            failed: entries.len(),
            ..Default::default()
        };
    }
    configure_system_wide_ax_timeout();
    let deadline = Instant::now() + timeout;

    let mut by_pid: BTreeMap<u32, Vec<&RecoveryEntry>> = BTreeMap::new();
    for entry in entries {
        by_pid.entry(entry.pid).or_default().push(entry);
    }

    let mut total = MacOsRecoveryOutcome::default();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(by_pid.len());
        for (pid, pid_entries) in by_pid {
            let entry_count = pid_entries.len();
            handles.push((
                entry_count,
                scope.spawn(move || recover_single_pid(pid, &pid_entries, monitors, deadline)),
            ));
        }
        for (entry_count, jh) in handles {
            match jh.join() {
                Ok(part) => {
                    total.restored += part.restored;
                    total.skipped_visible += part.skipped_visible;
                    total.skipped_stale_pid += part.skipped_stale_pid;
                    total.failed += part.failed;
                }
                Err(_) => {
                    // Never drop entries silently on worker panic: preserve WAL & watchdog (`C2`).
                    total.failed += entry_count;
                }
            }
        }
    });
    total
}

fn recovery_frame(win: &AXUIElement, entry: &RecoveryEntry, frame: Rect) -> Option<Rect> {
    use aero_platform::HideMethod::{MacMinimizePending, MacMinimized};
    if !matches!(entry.hide_method, MacMinimized | MacMinimizePending) {
        return Some(frame);
    }
    match ax_copy_bool_attr(win, "AXMinimized").value.ok()? {
        false => Some(frame),
        true if entry.hide_method == MacMinimized && manager_minimize(win, false) => {
            ax_get_frame(win).value.ok()
        }
        true => None,
    }
}

// A single checkpoint per PID lets AppKit finish its display change before
// expansion. The main queue may be joining these workers. The callback
// holds no AX values and cannot write anything after recovery exits.
fn settle_fitted_batch(deadline: Instant) -> bool {
    use dispatch2::{DispatchQoS, DispatchQueue, DispatchTime, GlobalQueueIdentifier};
    let interval = Duration::from_millis(100);
    if deadline.saturating_duration_since(Instant::now()) <= interval {
        return false;
    }
    let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
        DispatchQoS::UserInitiated,
    ));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let when = DispatchTime::NOW.time(i64::try_from(interval.as_nanos()).unwrap_or(i64::MAX));
    queue
        .after(when, move || {
            let _ = tx.try_send(());
        })
        .is_ok()
        && rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
}

fn expand_fitted_batch(
    ops: &mut FreshRecoveryAxOps<'_>,
    pending: &[crate::recovery::FittedRestore],
    pid: u32,
    live_start: Option<u64>,
    deadline: Instant,
    out: &mut MacOsRecoveryOutcome,
) {
    if pending.is_empty() {
        return;
    }
    if !settle_fitted_batch(deadline) {
        out.failed += pending.len();
        return;
    }
    for tile in pending {
        let current = || {
            Instant::now() < deadline
                && process_start_time_us(pid) == live_start
                && cg_fallback_recovery_monitors()
                    .iter()
                    .any(|m| m.rect.contains_rect(tile.target()))
                && Instant::now() < deadline
        };
        if tile.expand(ops, current) {
            out.restored += 1;
        } else {
            out.failed += 1;
        }
    }
}

// Enumeration can block in AX while displays change under the worker.
fn fitted_position_current(
    pid: u32,
    start: Option<u64>,
    deadline: Instant,
    live: Rect,
    target: Rect,
) -> bool {
    Instant::now() < deadline
        && process_start_time_us(pid) == start
        && crate::recovery::can_position_fitted(live, target, &cg_fallback_recovery_monitors())
        && Instant::now() < deadline
}

fn verified_entries<'a>(
    pid: u32,
    entries: &[&'a RecoveryEntry],
    live_start: Option<u64>,
    out: &mut MacOsRecoveryOutcome,
) -> Vec<&'a RecoveryEntry> {
    // Filter recycled/dead PIDs strictly BEFORE any AX IPC (`M1`).
    let mut verified: Vec<&RecoveryEntry> = Vec::new();
    for &entry in entries {
        if live_start.is_none() && super::ffi::process_definitely_gone(pid) {
            out.skipped_stale_pid += 1;
        } else if entry.process_start_time == 0 || live_start.is_none() {
            out.failed += 1;
        } else if live_start != Some(entry.process_start_time) {
            out.skipped_stale_pid += 1;
        } else {
            verified.push(entry);
        }
    }
    verified
}

fn recover_single_pid(
    pid: u32,
    entries: &[&RecoveryEntry],
    monitors: &[MacOsRecoveryMonitor],
    deadline: Instant,
) -> MacOsRecoveryOutcome {
    let mut out = MacOsRecoveryOutcome::default();
    let live_start = process_start_time_us(pid);

    let verified = verified_entries(pid, entries, live_start, &mut out);
    if verified.is_empty() {
        return out;
    }

    if Instant::now() >= deadline {
        out.failed += verified.len();
        return out;
    }

    let Some(app) = new_app_element_with_timeout(pid) else {
        out.failed += verified.len();
        return out;
    };
    let mut cg_snapshot: Option<CgRecoverySnapshot> = None;
    let Ok(list) = ax_copy_windows_result(&app) else {
        for &entry in &verified {
            apply_cg_recovery_fallback(entry, pid, monitors, &mut cg_snapshot, &mut out);
        }
        return out;
    };
    let live_windows: HashMap<_, _> = list.into_iter().collect();

    let mut ax_ops = FreshRecoveryAxOps {
        app: &app,
        windows: &live_windows,
    };
    let mut eui = EuiSessionState::new();
    let mut eui_started = false;
    let mut sim_tick = 1u64;
    let mut pending = Vec::new();

    for (idx, &entry) in verified.iter().enumerate() {
        if Instant::now() >= deadline {
            out.failed += verified.len() - idx;
            break;
        }
        let Some(wid) = u32::try_from(entry.handle.0).ok() else {
            out.failed += 1;
            continue;
        };
        let Some(win) = live_windows.get(&wid) else {
            apply_cg_recovery_fallback(entry, pid, monitors, &mut cg_snapshot, &mut out);
            continue;
        };
        let Ok(live_frame) = ax_get_frame(win).value else {
            out.failed += 1;
            continue;
        };

        if process_start_time_us(pid) != live_start {
            out.failed += 1;
            continue;
        }
        let Some(live_frame) = recovery_frame(win, entry, live_frame) else {
            out.failed += 1;
            continue;
        };
        match decide_macos_recovery_action(entry, live_start, live_frame, monitors) {
            MacOsRecoveryDecision::SkipStaleProcess => out.skipped_stale_pid += 1,
            MacOsRecoveryDecision::SkipAlreadyVisible => out.skipped_visible += 1,
            MacOsRecoveryDecision::RestoreTo(target_rect) => {
                let now = SimInstant(sim_tick);
                sim_tick = sim_tick.saturating_add(1);
                if !eui_started {
                    eui.begin_frame_batch(&mut ax_ops, now);
                    eui_started = true;
                }
                if crate::recovery::is_fitted_restore(entry, live_frame, target_rect) {
                    let current = || {
                        fitted_position_current(pid, live_start, deadline, live_frame, target_rect)
                    };
                    if let Some(tile) = crate::recovery::FittedRestore::position(
                        &mut ax_ops,
                        entry,
                        live_frame,
                        target_rect,
                        current,
                    ) {
                        pending.push(tile);
                    } else {
                        out.failed += 1;
                    }
                    continue;
                }
                let result =
                    eui.apply_size_pos_size(&mut ax_ops, entry.handle, 0, target_rect, now);
                if crate::recovery::verified_restore(&result, entry, live_start, monitors) {
                    out.restored += 1;
                } else {
                    out.failed += 1;
                }
            }
        }
    }

    expand_fitted_batch(&mut ax_ops, &pending, pid, live_start, deadline, &mut out);
    if eui_started {
        let _ = eui.maybe_restore(&mut ax_ops, SimInstant(sim_tick + 1_000_000), true);
    }
    out
}
