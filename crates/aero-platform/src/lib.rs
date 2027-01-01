#![forbid(unsafe_code, clippy::disallowed_methods, clippy::disallowed_types)]

//! Pure platform-boundary contracts for `aerogrid` (TDD.md §2, §6.1).
//!
//! Contains zero OS FFI, zero syscalls, and zero wall-clock reads.

use std::sync::atomic::{AtomicU64, Ordering};

use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod backend;
#[cfg(feature = "test-support")]
pub use backend::mock;
pub use backend::{
    ApplyOutcome, CommandToken, DesiredLayoutPlan, FocusOp, HideMethod, NativeWindowStateOp,
    PlatformBackend, PlatformEvent, PointerHit, RecoveryEntry, RestoreSummary, RpcPayload,
    RuntimeBackendConfig, TrayAction, TrayMenuState, VolumeOp, WindowCreationInfo, WindowHideOp,
    WindowShowMoveOp, WorkspaceDesktopSnapshot,
};

/// Monotonic simulated or injected timestamp in microseconds (TDD.md §3.1).
///
/// Replaces `std::time::Instant` in `aero-core` so L1/L4 tests advance time
/// deterministically without sleeping.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct SimInstant(pub u64);

impl SimInstant {
    /// Returns a new instant offset forward by `us` microseconds (saturating).
    #[must_use]
    pub const fn saturating_add_us(self, us: u64) -> Self {
        Self(self.0.saturating_add(us))
    }

    /// Returns a new instant offset forward by `millis` milliseconds (saturating).
    #[must_use]
    pub const fn plus_millis(self, millis: u64) -> Self {
        Self(self.0.saturating_add(millis.saturating_mul(1_000)))
    }

    /// Returns elapsed microseconds from `earlier` to `self`, saturating at `0`.
    pub const fn saturating_duration_since_us(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

/// Abstract monotonic clock injected into daemon/reconciler components.
pub trait Clock: Send + Sync {
    fn now(&self) -> SimInstant;
}

/// Deterministic virtual clock used by L1/L4 tests (`AGENTS.md §2.4`).
#[derive(Debug, Default)]
pub struct SimClock {
    now_us: AtomicU64,
}

impl SimClock {
    pub const fn new(initial_us: u64) -> Self {
        Self {
            now_us: AtomicU64::new(initial_us),
        }
    }

    pub fn advance_us(&self, delta_us: u64) -> SimInstant {
        let mut prev = self.now_us.load(Ordering::SeqCst);
        loop {
            let next = prev.saturating_add(delta_us);
            match self
                .now_us
                .compare_exchange_weak(prev, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return SimInstant(next),
                Err(observed) => prev = observed,
            }
        }
    }

    pub fn advance_ms(&self, delta_ms: u64) -> SimInstant {
        self.advance_us(delta_ms.saturating_mul(1_000))
    }
}

impl Clock for SimClock {
    fn now(&self) -> SimInstant {
        SimInstant(self.now_us.load(Ordering::SeqCst))
    }
}

/// 2D integer point in a monitor's canonical top-left-origin coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

/// Non-negative 2D integer dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

impl Size {
    #[must_use]
    pub const fn new(width: i32, height: i32) -> Self {
        Self { width, height }
    }
}

/// Canonical top-left-origin rectangle (`x`, `y`, `width`, `height`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    fn right_i64(self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    fn bottom_i64(self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    pub const fn center(self) -> Point {
        Point {
            x: self.x.saturating_add(self.width / 2),
            y: self.y.saturating_add(self.height / 2),
        }
    }

    pub fn contains_point(self, pt: Point) -> bool {
        if self.width <= 0 || self.height <= 0 {
            return false;
        }
        let px = i64::from(pt.x);
        let py = i64::from(pt.y);
        px >= i64::from(self.x)
            && px < self.right_i64()
            && py >= i64::from(self.y)
            && py < self.bottom_i64()
    }

    pub fn contains_rect(self, other: Self) -> bool {
        if self.width < 0 || self.height < 0 || other.width < 0 || other.height < 0 {
            return false;
        }
        i64::from(other.x) >= i64::from(self.x)
            && i64::from(other.y) >= i64::from(self.y)
            && other.right_i64() <= self.right_i64()
            && other.bottom_i64() <= self.bottom_i64()
    }

    #[must_use]
    pub fn outset(self, delta: i32) -> Self {
        let (x, width) = outset_axis(self.x, self.width, delta);
        let (y, height) = outset_axis(self.y, self.height, delta);
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

fn outset_axis(origin: i32, extent: i32, delta: i32) -> (i32, i32) {
    let min_i32 = i64::from(i32::MIN);
    let max_i32 = i64::from(i32::MAX);
    let orig = i64::from(origin);
    let width = i64::from(extent).max(0);
    let end = orig + width;
    let delta_i64 = i64::from(delta);

    let (new_orig, new_width) = if delta_i64 >= 0 {
        let desired_w = width.saturating_add(delta_i64.saturating_mul(2));
        let clamped_w = desired_w.min(max_i32);
        let left_expand = (clamped_w - width) / 2;
        let mut candidate_orig = (orig - left_expand).clamp(min_i32, max_i32);
        if candidate_orig + clamped_w < end {
            candidate_orig = (end - clamped_w).clamp(min_i32, max_i32);
        }
        (candidate_orig, clamped_w)
    } else {
        let shrunk_orig = orig - delta_i64;
        let shrunk_end = end + delta_i64;
        if shrunk_orig >= shrunk_end {
            (i64::midpoint(orig, end).clamp(min_i32, max_i32), 0)
        } else {
            (
                shrunk_orig.clamp(min_i32, max_i32),
                (shrunk_end - shrunk_orig).clamp(0, max_i32),
            )
        }
    };

    let out_orig =
        i32::try_from(new_orig).unwrap_or(if new_orig < 0 { i32::MIN } else { i32::MAX });
    let out_width = i32::try_from(new_width).unwrap_or(i32::MAX);
    (out_orig, out_width)
}

/// Coordinate unit system reported by a platform backend (TDD.md §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CoordSpace {
    /// macOS (AppKit/CG/AX points) and Linux Wayland (logical compositor coords).
    Logical,
    /// Linux X11 (`RandR` physical pixels) and Windows (`PerMonitorV2` physical pixels).
    Physical,
}

/// Stable platform monitor metadata consumed by `aero-core`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: String,
    pub name: String,
    pub is_primary: bool,
    pub rect: Rect,
    pub work_area: Rect,
    pub coord_space: CoordSpace,
    pub scale_factor: f64,
    /// Subtracted once from workspace tiling root physical height (`1` on macOS, `0` elsewhere).
    pub tiling_height_inset: u32,
    /// One-based position in the original `AppKit` screen snapshot, independent of spatial order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appkit_screen_index: Option<std::num::NonZeroU32>,
}

impl MonitorInfo {
    #[must_use]
    pub fn valid_output_id(id: &str) -> bool {
        !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control)
    }

    /// GNOME's bridge ID is an ordinal. Prefer the named output and never
    /// store an ordinal fallback or the pre-handshake Wayland placeholder.
    #[must_use]
    pub fn preference_id(&self) -> Option<&str> {
        let id = match self.id.as_str() {
            "wayland-bootstrap-0" | "x11-screen-0" | "__virtual_fallback__" => return None,
            id if id.starts_with("gnome-mon-") => self.name.as_str(),
            id => id,
        };
        if ["monitor-", "kde-mon-", "RANDR-"].iter().any(|prefix| {
            id.strip_prefix(prefix)
                .is_some_and(|n| n.parse::<usize>().is_ok())
        }) {
            return None;
        }
        Self::valid_output_id(id).then_some(id)
    }

    /// Multiplier translating logical config units (gaps, accordion-padding, resize) into this
    /// monitor's native coordinate space (TDD.md §3.3).
    pub fn unit_scale(&self) -> f64 {
        match self.coord_space {
            CoordSpace::Logical => 1.0,
            CoordSpace::Physical => {
                if self.scale_factor.is_finite() && self.scale_factor > 0.0 {
                    self.scale_factor
                } else {
                    1.0
                }
            }
        }
    }
}

/// Opaque OS-native window identifier (`CGWindowID`, X11 `Window`, `HWND`, or bridge UUID-mapped `u64`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PlatformWindowHandle(pub u64);

bitflags! {
    /// Explicit capabilities advertised by each `PlatformBackend` (TDD.md §6.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct BackendCapabilities: u32 {
        const MODAL_SINGLE_KEYS       = 1 << 0;
        const MODAL_SWALLOWS_UNBOUND  = 1 << 1;
        const DYNAMIC_HOTKEY_RELOAD   = 1 << 2;
        const POINTER_WARP            = 1 << 3;
        const POINTER_QUERY           = 1 << 4;
        const FOCUS_FOLLOWS_MOUSE     = 1 << 5;
        const ASYNC_CONFIGURE         = 1 << 6;
        const NATIVE_FULLSCREEN       = 1 << 7;
        const NATIVE_MINIMIZE         = 1 << 8;
        const WORKSPACE_CLEAN_UNMAP   = 1 << 9;
        const VOLUME_CONTROL          = 1 << 10;
        const LOGIN_ITEM              = 1 << 11;
        const TRAY_ICON               = 1 << 12;
        /// Require generation-bound restoration evidence for Wayland hides.
        const KWIN_SHOW_RECEIPTS      = 1 << 13;
    }
}

bitflags! {
    /// Canonical cross-platform hotkey modifiers (TDD.md §4.3).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct KeyModifiers: u8 {
        const SHIFT = 1 << 0;
        const CTRL  = 1 << 1;
        const ALT   = 1 << 2;
        const SUPER = 1 << 3;
    }
}

/// Pre-preset logical key notation (used by Linux X11/GNOME/KDE via XKB Group-0 keysyms).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LogicalKey(pub String);

/// Post-preset hardware-positional key (used by macOS Carbon & Windows Set-1 scan codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PhysicalKey {
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Minus,
    Equal,
    Period,
    Comma,
    Slash,
    Backslash,
    Quote,
    Semicolon,
    Backtick,
    LeftSquareBracket,
    RightSquareBracket,
    IsoSection,
    Space,
    Enter,
    Esc,
    Backspace,
    Tab,
    Left,
    Down,
    Up,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    ForwardDelete,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    Keypad0,
    Keypad1,
    Keypad2,
    Keypad3,
    Keypad4,
    Keypad5,
    Keypad6,
    Keypad7,
    Keypad8,
    Keypad9,
    KeypadClear,
    KeypadDecimalMark,
    KeypadDivide,
    KeypadEnter,
    KeypadEqual,
    KeypadMinus,
    KeypadMultiply,
    KeypadPlus,
}

impl PhysicalKey {
    /// Function keys can be registered without modifiers on Plasma.
    #[must_use]
    pub const fn is_function_key(self) -> bool {
        matches!(
            self,
            Self::F1
                | Self::F2
                | Self::F3
                | Self::F4
                | Self::F5
                | Self::F6
                | Self::F7
                | Self::F8
                | Self::F9
                | Self::F10
                | Self::F11
                | Self::F12
                | Self::F13
                | Self::F14
                | Self::F15
                | Self::F16
                | Self::F17
                | Self::F18
                | Self::F19
                | Self::F20
        )
    }
}

/// Dual-representation keybinding eliminating cross-OS Dvorak/Colemak double-remapping (TDD.md §4.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledBinding {
    pub id: u32,
    pub raw_notation: String,
    pub modifiers: KeyModifiers,
    pub logical_key: LogicalKey,
    pub ansi_physical_key: PhysicalKey,
    pub repeatable: bool,
}

/// Compiled active-mode keymap swapped atomically into platform hotkey listeners.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledKeymap {
    pub mode: String,
    pub bindings: Vec<CompiledBinding>,
}

/// True iff `mode != "main"` and the mode contains any modifierless non-Function single-key binding
/// that requires GNOME `Main.pushModal` or the KDE modal overlay.
#[must_use]
pub fn mode_needs_modal_grab(mode: &str, bindings: &[CompiledBinding]) -> bool {
    mode != "main"
        && bindings
            .iter()
            .any(|b| b.modifiers.is_empty() && !b.ansi_physical_key.is_function_key())
}

/// Normalized platform errors surfaced to the Brain and CLI (TDD.md §6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
pub enum PlatformError {
    #[error("backend capability unsupported: {0}")]
    CapabilityUnsupported(std::borrow::Cow<'static, str>),
    #[error("access denied by OS security boundary")]
    AccessDenied,
    #[error("compositor bridge disconnected")]
    BridgeDisconnected,
    #[error("platform operation timed out")]
    Timeout,
    #[error("target window no longer exists")]
    WindowGone,
    #[error("WAL persistence failed: {0}")]
    WalFailed(String),
    #[error("OS backend error: {0}")]
    OsError(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_edits_are_not_bridge_actions() {
        use backend::{TrayAction, TrayRuleEdit};
        let edit = TrayAction::EditAppRule(TrayRuleEdit {
            request_id: 1,
            token: 2,
            origin: "G".into(),
            rule_generation: 3,
            revision: [0; 32],
            floating: true,
            workspace: None,
        });
        assert!(serde_json::to_string(&edit).is_err());
        let payload = serde_json::json!({"EditAppRule": {
            "request_id": 1, "token": 2, "origin": "G", "rule_generation": 3,
            "revision": vec![0_u8; 32],
            "floating": true, "workspace": null
        }});
        assert!(serde_json::from_value::<TrayAction>(payload).is_err());
    }

    #[test]
    fn sim_clock_advances_deterministically_and_saturates_without_wrapping() {
        let clock = SimClock::new(100);
        assert_eq!(clock.now(), SimInstant(100));
        assert_eq!(clock.advance_ms(5), SimInstant(5_100));
        assert_eq!(
            clock.now().saturating_duration_since_us(SimInstant(100)),
            5_000
        );
        assert_eq!(SimInstant(10).plus_millis(2), SimInstant(2_010));

        let overflow = SimClock::new(100);
        assert_eq!(overflow.advance_ms(u64::MAX), SimInstant(u64::MAX));
        assert_eq!(overflow.now(), SimInstant(u64::MAX));

        let near_max = SimClock::new(u64::MAX - 10);
        assert_eq!(near_max.advance_us(100), SimInstant(u64::MAX));
        assert_eq!(near_max.now(), SimInstant(u64::MAX));
    }

    #[test]
    fn monitor_unit_scale_matches_coord_space_and_guards_invalid_scales() {
        let base = MonitorInfo {
            id: "m1".to_owned(),
            name: "Built-in".to_owned(),
            is_primary: true,
            rect: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 25, 1920, 1055),
            coord_space: CoordSpace::Logical,
            scale_factor: 2.0,
            appkit_screen_index: None,
            tiling_height_inset: 1,
        };
        assert!((base.unit_scale() - 1.0).abs() < f64::EPSILON);

        let physical = MonitorInfo {
            coord_space: CoordSpace::Physical,
            scale_factor: 1.5,
            appkit_screen_index: None,
            tiling_height_inset: 0,
            ..base.clone()
        };
        assert!((physical.unit_scale() - 1.5).abs() < f64::EPSILON);

        for invalid in [0.0, -1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let degenerate = MonitorInfo {
                coord_space: CoordSpace::Physical,
                scale_factor: invalid,
                ..base.clone()
            };
            assert!((degenerate.unit_scale() - 1.0).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn rect_containment_and_outset_handle_negative_and_overflow_boundaries() {
        let monitor = Rect::new(0, 0, 1920, 1080);
        let exact_fullscreen = Rect::new(0, 0, 1920, 1080);
        assert!(exact_fullscreen.outset(1).contains_rect(monitor));
        assert_eq!(monitor.center(), Point { x: 960, y: 540 });
        assert!(monitor.contains_point(Point { x: 0, y: 0 }));
        assert!(!monitor.contains_point(Point { x: 1920, y: 1080 }));

        // Negative dimensions must never produce false-positive containment or negative widths.
        let disjoint_neg = Rect::new(999_999, 999_999, -1_000_000, -1_000_000);
        assert!(!Rect::new(0, 0, 100, 100).contains_rect(disjoint_neg));
        assert!(!disjoint_neg.contains_rect(Rect::new(0, 0, 10, 10)));
        assert!(!Rect::new(0, 0, -10, 10).contains_point(Point { x: 0, y: 0 }));

        let collapsed = Rect::new(0, 0, 10, 10).outset(-20);
        assert_eq!(collapsed, Rect::new(5, 5, 0, 0));

        // Positive outset must never shrink or fail to contain the original rectangle.
        let small = Rect::new(0, 0, 100, 100);
        let maxed = small.outset(i32::MAX);
        assert!(maxed.width >= small.width && maxed.height >= small.height);
        assert!(maxed.contains_rect(small));

        // i32::MAX right-edge saturation must not cause false-positive containment.
        let near_edge_small = Rect::new(i32::MAX - 10, 0, 100, 100);
        let near_edge_large = Rect::new(i32::MAX - 10, 0, 1000, 100);
        assert!(!near_edge_small.contains_rect(near_edge_large));
        assert!(near_edge_large.contains_rect(near_edge_small));
    }

    #[test]
    fn capabilities_round_trip_json() {
        let caps = BackendCapabilities::MODAL_SINGLE_KEYS
            | BackendCapabilities::POINTER_WARP
            | BackendCapabilities::WORKSPACE_CLEAN_UNMAP;
        let json = serde_json::to_string(&caps).ok();
        assert!(json.is_some());
        let decoded: Option<BackendCapabilities> = json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        assert_eq!(decoded, Some(caps));
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn mock_platform_backend_tracks_geometry_hides_focus_pointer_and_recovery() {
        use std::time::Duration;

        let caps = BackendCapabilities::MODAL_SINGLE_KEYS | BackendCapabilities::POINTER_WARP;
        let backend = mock::MockPlatformBackend::new(caps);
        assert_eq!(backend.capabilities(), caps);

        let h1 = PlatformWindowHandle(101);
        let h2 = PlatformWindowHandle(202);
        let r1 = Rect::new(0, 0, 960, 1080);
        let r2 = Rect::new(960, 0, 960, 1080);

        backend.dispatch_show_and_move(
            1,
            vec![WindowShowMoveOp {
                handle: h1,
                tx_gen: 1,
                topology_epoch: 1,
                unhide: true,
                target_rect: r1,
                is_floating: false,
                is_native_fullscreen: false,
                cross_dpi_move: false,
            }],
        );
        backend.dispatch_hide_and_focus(
            1,
            vec![WindowHideOp {
                handle: h2,
                tx_gen: 1,
                topology_epoch: 1,
                method: HideMethod::CornerPark,
                corner_attempt: None,
                resize_park: None,
                park_position: Some(Point { x: 1919, y: 1079 }),
                restore_rect: r2,
            }],
            Some(FocusOp {
                target: Some(h1),
                focus_gen: 1,
                raise: true,
            }),
        );
        backend.dispatch_warp_pointer(1, Point { x: 480, y: 540 });

        assert_eq!(backend.observed_rect(h1), Some(r1));
        assert!(!backend.is_hidden(h1));
        assert!(backend.is_hidden(h2));
        assert_eq!(backend.focused_window(), Some(h1));
        assert_eq!(backend.pointer_position(), Point { x: 480, y: 540 });

        backend.set_fail_restore_count(1);
        let partial = backend.restore_all_windows_blocking(
            &[
                RecoveryEntry {
                    handle: h2,
                    pid: 42,
                    process_start_time: 1_000,
                    restore_rect: r2,
                    parked_corner_pos: Some(Point { x: 1919, y: 1079 }),
                    hide_method: HideMethod::CornerPark,
                    parked_size: None,
                    taskbar_removed: false,
                },
                RecoveryEntry {
                    handle: h1,
                    pid: 42,
                    process_start_time: 1_000,
                    restore_rect: r1,
                    parked_corner_pos: None,
                    hide_method: HideMethod::CornerPark,
                    parked_size: None,
                    taskbar_removed: false,
                },
            ],
            Duration::from_millis(1500),
        );
        assert!(!partial.all_restored());
        assert_eq!(partial.restored, 1);
        assert_eq!(partial.failed, 1);
        assert!(!backend.is_hidden(h2));
        assert_eq!(backend.observed_rect(h2), Some(r2));
    }
}
