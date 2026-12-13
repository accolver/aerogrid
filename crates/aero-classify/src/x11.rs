//! Pure, zero-FFI Linux X11 (ICCCM / EWMH / Motif / GTK CSD) window classifier and
//! root-relative strut work-area solver (`TDD.md §8.2, §12.1 L2`).
//!
//! Operates strictly against abstract attribute snapshots so all `fixtures/x11-dumps/`
//! regression fixtures run identically on Linux, macOS, and Windows CI without X11 libraries.

use serde::{Deserialize, Serialize};

use crate::WindowDecision;

/// EWMH `_NET_WM_WINDOW_TYPE` atom classification.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum X11WindowType {
    Desktop,
    Dock,
    Toolbar,
    Menu,
    Utility,
    Splash,
    Dialog,
    DropdownMenu,
    PopupMenu,
    Tooltip,
    Notification,
    Combo,
    Dnd,
    Normal,
    Other(String),
}

impl X11WindowType {
    /// Parses a canonical EWMH `_NET_WM_WINDOW_TYPE_*` atom name.
    #[must_use]
    pub fn from_atom_name(name: &str) -> Self {
        match name {
            "_NET_WM_WINDOW_TYPE_DESKTOP" => Self::Desktop,
            "_NET_WM_WINDOW_TYPE_DOCK" => Self::Dock,
            "_NET_WM_WINDOW_TYPE_TOOLBAR" => Self::Toolbar,
            "_NET_WM_WINDOW_TYPE_MENU" => Self::Menu,
            "_NET_WM_WINDOW_TYPE_UTILITY" => Self::Utility,
            "_NET_WM_WINDOW_TYPE_SPLASH" => Self::Splash,
            "_NET_WM_WINDOW_TYPE_DIALOG" => Self::Dialog,
            "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU" => Self::DropdownMenu,
            "_NET_WM_WINDOW_TYPE_POPUP_MENU" => Self::PopupMenu,
            "_NET_WM_WINDOW_TYPE_TOOLTIP" => Self::Tooltip,
            "_NET_WM_WINDOW_TYPE_NOTIFICATION" => Self::Notification,
            "_NET_WM_WINDOW_TYPE_COMBO" => Self::Combo,
            "_NET_WM_WINDOW_TYPE_DND" => Self::Dnd,
            "_NET_WM_WINDOW_TYPE_NORMAL" => Self::Normal,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Returns `true` for non-managed shell/overlay window types that must be ignored.
    #[must_use]
    pub const fn is_ignored_overlay(&self) -> bool {
        matches!(
            self,
            Self::Desktop
                | Self::Dock
                | Self::Menu
                | Self::DropdownMenu
                | Self::PopupMenu
                | Self::Tooltip
                | Self::Notification
                | Self::Combo
                | Self::Dnd
        )
    }

    /// Returns `true` for EWMH window types that default to floating.
    #[must_use]
    pub const fn is_floating_type(&self) -> bool {
        matches!(
            self,
            Self::Dialog | Self::Utility | Self::Toolbar | Self::Splash
        )
    }
}

/// Subset of EWMH `_NET_WM_STATE` flags relevant to classification and lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct X11WmState {
    pub modal: bool,
    pub fullscreen: bool,
    pub hidden: bool,
    pub skip_taskbar: bool,
    pub skip_pager: bool,
    pub above: bool,
    pub below: bool,
    pub sticky: bool,
    pub demands_attention: bool,
}

/// Subset of ICCCM `WM_NORMAL_HINTS` (`XSizeHints`) relevant to classification and floating geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct X11SizeHints {
    pub min_width: Option<u32>,
    pub min_height: Option<u32>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub width_inc: Option<u32>,
    pub height_inc: Option<u32>,
    pub base_width: Option<u32>,
    pub base_height: Option<u32>,
}

impl X11SizeHints {
    /// Returns `true` when `WM_NORMAL_HINTS` locks both width and height to a positive fixed size.
    ///
    /// Note: Terminal `width_inc`/`height_inc` (character-cell resize increments) intentionally do
    /// NOT cause a window to float and are ignored while tiling (`TDD.md §8.2`).
    #[must_use]
    pub const fn is_fixed_size(self) -> bool {
        matches!(
            (self.min_width, self.max_width, self.min_height, self.max_height),
            (Some(min_w), Some(max_w), Some(min_h), Some(max_h))
                if min_w > 0 && min_h > 0 && min_w == max_w && min_h == max_h
        )
    }
}

/// Invisible client-side decoration drop-shadow margins advertised via `_GTK_FRAME_EXTENTS`
/// (`[left, right, top, bottom]`, `TDD.md §8.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct X11GtkFrameExtents {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

impl X11GtkFrameExtents {
    /// Maximum sane per-edge shadow extent accepted from untrusted clients (prevents overflow or
    /// hostile clients pushing windows offscreen via giant `_GTK_FRAME_EXTENTS`).
    pub const MAX_EXTENT_PX: u32 = 128;

    /// Constructs clamped shadow extents from raw `[left, right, top, bottom]` cardinals.
    #[must_use]
    pub fn from_cardinals(raw: [u32; 4]) -> Self {
        Self {
            left: raw[0].min(Self::MAX_EXTENT_PX),
            right: raw[1].min(Self::MAX_EXTENT_PX),
            top: raw[2].min(Self::MAX_EXTENT_PX),
            bottom: raw[3].min(Self::MAX_EXTENT_PX),
        }
    }

    /// Expands a visible target rectangle `(x, y, w, h)` to the outer X11 geometry that accounts
    /// for invisible GTK client-side shadows.
    #[must_use]
    pub fn expand_visible_rect(self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32, u32, u32) {
        let left = i32::try_from(self.left.min(Self::MAX_EXTENT_PX)).unwrap_or(0);
        let right = i32::try_from(self.right.min(Self::MAX_EXTENT_PX)).unwrap_or(0);
        let top = i32::try_from(self.top.min(Self::MAX_EXTENT_PX)).unwrap_or(0);
        let bottom = i32::try_from(self.bottom.min(Self::MAX_EXTENT_PX)).unwrap_or(0);

        let outer_x = x.saturating_sub(left);
        let outer_y = y.saturating_sub(top);
        let outer_w = w.max(1).saturating_add(left).saturating_add(right).max(1);
        let outer_h = h.max(1).saturating_add(top).saturating_add(bottom).max(1);
        (
            outer_x,
            outer_y,
            u32::try_from(outer_w).unwrap_or(1),
            u32::try_from(outer_h).unwrap_or(1),
        )
    }

    /// Strips invisible GTK client-side shadows from an observed outer X11 window rectangle to
    /// recover the visible frame rectangle.
    #[must_use]
    pub fn inset_outer_rect(self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let left = i32::try_from(self.left.min(Self::MAX_EXTENT_PX)).unwrap_or(0);
        let right = i32::try_from(self.right.min(Self::MAX_EXTENT_PX)).unwrap_or(0);
        let top = i32::try_from(self.top.min(Self::MAX_EXTENT_PX)).unwrap_or(0);
        let bottom = i32::try_from(self.bottom.min(Self::MAX_EXTENT_PX)).unwrap_or(0);

        let vis_x = x.saturating_add(left);
        let vis_y = y.saturating_add(top);
        let vis_w = w.saturating_sub(left).saturating_sub(right).max(1);
        let vis_h = h.saturating_sub(top).saturating_sub(bottom).max(1);
        (vis_x, vis_y, vis_w, vis_h)
    }
}

/// All 4 ICCCM §4.1.7 keyboard input focus models (`TDD.md §8.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum X11FocusModel {
    /// `WM_HINTS.input == false` and no `WM_TAKE_FOCUS`: WM never focuses this window.
    NoInput,
    /// `WM_HINTS.input == true` (or unset, ICCCM default) and no `WM_TAKE_FOCUS`: `SetInputFocus`.
    Passive,
    /// `WM_HINTS.input == true` (or unset) and `WM_TAKE_FOCUS`: `SetInputFocus` + `WM_TAKE_FOCUS`.
    LocallyActive,
    /// `WM_HINTS.input == false` and `WM_TAKE_FOCUS`: send `WM_TAKE_FOCUS` with fresh timestamp.
    GloballyActive,
}

impl X11FocusModel {
    /// Derives the ICCCM §4.1.7 focus model from `WM_HINTS.input` (default `true` when omitted)
    /// and `WM_PROTOCOLS` membership of `WM_TAKE_FOCUS`.
    #[must_use]
    pub const fn from_icccm(input_hint: Option<bool>, supports_wm_take_focus: bool) -> Self {
        let input = match input_hint {
            Some(v) => v,
            None => true,
        };
        match (input, supports_wm_take_focus) {
            (false, false) => Self::NoInput,
            (true, false) => Self::Passive,
            (true, true) => Self::LocallyActive,
            (false, true) => Self::GloballyActive,
        }
    }
}

/// EWMH `_NET_WM_STRUT_PARTIAL` (12 cardinals) or legacy `_NET_WM_STRUT` (4 cardinals, expanded to
/// full root span) anchored relative to the X11 root screen bounding box (`TDD.md §8.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct X11StrutPartial {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
    pub left_start_y: u32,
    pub left_end_y: u32,
    pub right_start_y: u32,
    pub right_end_y: u32,
    pub top_start_x: u32,
    pub top_end_x: u32,
    pub bottom_start_x: u32,
    pub bottom_end_x: u32,
}

impl X11StrutPartial {
    /// Builds a partial strut from the 12 raw `_NET_WM_STRUT_PARTIAL` cardinals.
    #[must_use]
    pub const fn from_partial_cardinals(c: [u32; 12]) -> Self {
        Self {
            left: c[0],
            right: c[1],
            top: c[2],
            bottom: c[3],
            left_start_y: c[4],
            left_end_y: c[5],
            right_start_y: c[6],
            right_end_y: c[7],
            top_start_x: c[8],
            top_end_x: c[9],
            bottom_start_x: c[10],
            bottom_end_x: c[11],
        }
    }

    /// Expands a legacy 4-cardinal `_NET_WM_STRUT` into a full-root-span partial strut.
    #[must_use]
    pub const fn from_legacy_cardinals(c: [u32; 4], root_width: u32, root_height: u32) -> Self {
        let max_x = root_width.saturating_sub(1);
        let max_y = root_height.saturating_sub(1);
        Self {
            left: c[0],
            right: c[1],
            top: c[2],
            bottom: c[3],
            left_start_y: 0,
            left_end_y: max_y,
            right_start_y: 0,
            right_end_y: max_y,
            top_start_x: 0,
            top_end_x: max_x,
            bottom_start_x: 0,
            bottom_end_x: max_x,
        }
    }
}

/// Simple physical pixel rectangle used for pure strut subtraction inside `aero-classify::x11`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct X11Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl X11Rect {
    #[must_use]
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Subtracts root-relative EWMH `_NET_WM_STRUT_PARTIAL` spans from a single `RandR` monitor rect
/// (`TDD.md §8.2`), clamping so the usable `work_area` never collapses below `1×1`.
///
/// Per EWMH, strut depths (`left`, `right`, `top`, `bottom`) are measured from the edges of the
/// virtual X11 root screen `(0, 0, root_width, root_height)`, NOT from each monitor's local edge.
#[must_use]
pub fn compute_monitor_work_area(
    monitor: X11Rect,
    root_width: u32,
    root_height: u32,
    struts: &[X11StrutPartial],
) -> X11Rect {
    if monitor.width <= 0 || monitor.height <= 0 {
        return monitor;
    }
    let mon_left = i64::from(monitor.x);
    let mon_top = i64::from(monitor.y);
    let mon_right = mon_left + i64::from(monitor.width);
    let mon_bottom = mon_top + i64::from(monitor.height);
    let root_w = i64::from(root_width);
    let root_h = i64::from(root_height);

    let mut work_left = mon_left;
    let mut work_top = mon_top;
    let mut work_right = mon_right;
    let mut work_bottom = mon_bottom;

    for s in struts {
        if s.left > 0
            && span_overlaps(
                mon_top,
                mon_bottom,
                i64::from(s.left_start_y),
                i64::from(s.left_end_y),
            )
        {
            let edge = i64::from(s.left);
            if edge > mon_left && edge < mon_right {
                work_left = work_left.max(edge);
            }
        }
        if s.right > 0
            && span_overlaps(
                mon_top,
                mon_bottom,
                i64::from(s.right_start_y),
                i64::from(s.right_end_y),
            )
        {
            let edge = root_w - i64::from(s.right);
            if edge > mon_left && edge < mon_right {
                work_right = work_right.min(edge);
            }
        }
        if s.top > 0
            && span_overlaps(
                mon_left,
                mon_right,
                i64::from(s.top_start_x),
                i64::from(s.top_end_x),
            )
        {
            let edge = i64::from(s.top);
            if edge > mon_top && edge < mon_bottom {
                work_top = work_top.max(edge);
            }
        }
        if s.bottom > 0
            && span_overlaps(
                mon_left,
                mon_right,
                i64::from(s.bottom_start_x),
                i64::from(s.bottom_end_x),
            )
        {
            let edge = root_h - i64::from(s.bottom);
            if edge > mon_top && edge < mon_bottom {
                work_bottom = work_bottom.min(edge);
            }
        }
    }

    // Never allow conflicting/hostile docks to invert or zero-collapse a monitor's work area.
    if work_right <= work_left || work_bottom <= work_top {
        return monitor;
    }

    X11Rect {
        x: i32::try_from(work_left).unwrap_or(monitor.x),
        y: i32::try_from(work_top).unwrap_or(monitor.y),
        width: i32::try_from(work_right - work_left)
            .unwrap_or(monitor.width)
            .max(1),
        height: i32::try_from(work_bottom - work_top)
            .unwrap_or(monitor.height)
            .max(1),
    }
}

/// Checks whether a half-open monitor interval `[mon_start, mon_end)` overlaps an EWMH inclusive
/// strut interval `[strut_start, strut_end]`.
const fn span_overlaps(mon_start: i64, mon_end: i64, strut_start: i64, strut_end: i64) -> bool {
    strut_start <= strut_end && strut_start < mon_end && strut_end >= mon_start
}

/// Parses `Xft.dpi` from the X11 root `RESOURCE_MANAGER` property into a physical `scale_factor`
/// (`Xft.dpi / 96.0`, clamped to `[0.5, 4.0]`, defaulting to `1.0`).
#[must_use]
pub fn parse_xft_dpi_scale(resource_manager: &str) -> f64 {
    let mut scale = 1.0_f64;
    for line in resource_manager.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key == "Xft.dpi" || key == "*dpi" || key == "*.dpi" {
            if let Ok(dpi) = value.trim().parse::<f64>() {
                if dpi.is_finite() && (48.0..=384.0).contains(&dpi) {
                    scale = dpi / 96.0;
                }
            }
        }
    }
    scale
}

/// Complete pure-data snapshot of an X11 window's ICCCM/EWMH properties for classification.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct X11WindowSnapshot {
    pub override_redirect: bool,
    pub input_only: bool,
    #[serde(default)]
    pub window_types: Vec<X11WindowType>,
    #[serde(default)]
    pub wm_state: X11WmState,
    pub transient_for: Option<u32>,
    #[serde(default)]
    pub size_hints: X11SizeHints,
    pub wm_class_instance: Option<String>,
    pub wm_class_name: Option<String>,
    pub title: Option<String>,
    /// `WM_HINTS.input` flag (`None` means omitted -> ICCCM default `true`).
    pub icccm_input_hint: Option<bool>,
    pub supports_wm_take_focus: bool,
    pub supports_wm_delete_window: bool,
    #[serde(default)]
    pub gtk_frame_extents: X11GtkFrameExtents,
}

impl X11WindowSnapshot {
    /// Returns the ICCCM §4.1.7 keyboard input focus model for this window.
    #[must_use]
    pub const fn focus_model(&self) -> X11FocusModel {
        X11FocusModel::from_icccm(self.icccm_input_hint, self.supports_wm_take_focus)
    }
}

/// Orthogonal X11 window classification preserving `base_decision` (`Tile` / `Float` / `Ignore`)
/// alongside native fullscreen state so exiting `_NET_WM_STATE_FULLSCREEN` restores floating
/// dialogs faithfully.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct X11WindowClassification {
    pub base_decision: WindowDecision,
    pub is_fullscreen: bool,
    pub focus_model: X11FocusModel,
}

impl X11WindowClassification {
    #[must_use]
    pub const fn effective_decision(self) -> WindowDecision {
        match self.base_decision {
            WindowDecision::Ignore => WindowDecision::Ignore,
            WindowDecision::Tile
            | WindowDecision::Float
            | WindowDecision::Popup
            | WindowDecision::Fullscreen => {
                if self.is_fullscreen {
                    WindowDecision::Fullscreen
                } else {
                    self.base_decision
                }
            }
        }
    }
}

/// Classifies an X11 window into its orthogonal base decision, fullscreen flag, and ICCCM focus
/// model (`TDD.md §8.2`).
///
/// EWMH precedence rule: `_NET_WM_WINDOW_TYPE` is ordered by client preference; the first
/// recognized standard type determines overlay vs floating vs normal, except any ignored overlay
/// type or `override_redirect` / `InputOnly` immediately returns `Ignore`.
#[must_use]
pub fn classify_x11_window_full(snapshot: &X11WindowSnapshot) -> X11WindowClassification {
    let focus_model = snapshot.focus_model();

    if snapshot.override_redirect || snapshot.input_only {
        return X11WindowClassification {
            base_decision: WindowDecision::Ignore,
            is_fullscreen: false,
            focus_model,
        };
    }

    // Inspect EWMH `_NET_WM_WINDOW_TYPE` in preference order (`Other(_)` falls through).
    let mut type_forces_float = false;
    for wt in &snapshot.window_types {
        if wt.is_ignored_overlay() {
            return X11WindowClassification {
                base_decision: WindowDecision::Ignore,
                is_fullscreen: false,
                focus_model,
            };
        }
        if wt.is_floating_type() {
            type_forces_float = true;
            break;
        }
        if matches!(wt, X11WindowType::Normal) {
            break;
        }
    }

    let should_float = type_forces_float
        || snapshot.wm_state.modal
        || snapshot.transient_for.is_some_and(|w| w != 0)
        || snapshot.size_hints.is_fixed_size();

    X11WindowClassification {
        base_decision: if should_float {
            WindowDecision::Float
        } else {
            WindowDecision::Tile
        },
        is_fullscreen: snapshot.wm_state.fullscreen,
        focus_model,
    }
}

/// Convenience projection of [`classify_x11_window_full`] to [`WindowDecision`].
#[must_use]
pub fn classify_x11_window(snapshot: &X11WindowSnapshot) -> WindowDecision {
    classify_x11_window_full(snapshot).effective_decision()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_relative_struts_subtract_only_overlapping_monitors() {
        // Dual horizontal 1920x1080 monitors: total root 3840x1080.
        let left_mon = X11Rect::new(0, 0, 1920, 1080);
        let right_mon = X11Rect::new(1920, 0, 1920, 1080);

        // Top Polybar on right monitor only (`top = 32`, x = 1920..=3839),
        // plus right-edge vertical dock on right monitor (`right = 48`, y = 0..=1079),
        // plus left-edge dock on left monitor (`left = 64`, y = 0..=1079).
        let struts = vec![
            X11StrutPartial {
                top: 32,
                top_start_x: 1920,
                top_end_x: 3839,
                ..X11StrutPartial::default()
            },
            X11StrutPartial {
                right: 48,
                right_start_y: 0,
                right_end_y: 1079,
                ..X11StrutPartial::default()
            },
            X11StrutPartial {
                left: 64,
                left_start_y: 0,
                left_end_y: 1079,
                ..X11StrutPartial::default()
            },
        ];

        assert_eq!(
            compute_monitor_work_area(left_mon, 3840, 1080, &struts),
            X11Rect::new(64, 0, 1856, 1080)
        );
        assert_eq!(
            compute_monitor_work_area(right_mon, 3840, 1080, &struts),
            X11Rect::new(1920, 32, 1872, 1048)
        );

        // Hostile strut covering the entire monitor falls back cleanly instead of inverting!
        let hostile = [X11StrutPartial::from_legacy_cardinals(
            [1000, 1000, 0, 0],
            1920,
            1080,
        )];
        assert_eq!(
            compute_monitor_work_area(left_mon, 1920, 1080, &hostile),
            left_mon
        );
    }

    #[test]
    fn gtk_frame_extents_roundtrip_and_clamp_hostile_values() {
        let ext = X11GtkFrameExtents::from_cardinals([26, 26, 23, 29]);
        let (ox, oy, ow, oh) = ext.expand_visible_rect(0, 32, 960, 1048);
        assert_eq!((ox, oy, ow, oh), (-26, 9, 1012, 1100));
        let (vx, vy, vw, vh) = ext.inset_outer_rect(
            ox,
            oy,
            i32::try_from(ow).unwrap_or(0),
            i32::try_from(oh).unwrap_or(0),
        );
        assert_eq!((vx, vy, vw, vh), (0, 32, 960, 1048));

        let hostile = X11GtkFrameExtents::from_cardinals([u32::MAX, 9999, 500, 500]);
        assert_eq!(hostile.left, X11GtkFrameExtents::MAX_EXTENT_PX);
        assert_eq!(hostile.right, X11GtkFrameExtents::MAX_EXTENT_PX);
    }

    #[test]
    fn xft_dpi_parser_handles_comments_fractional_and_invalid_values() {
        assert!((parse_xft_dpi_scale("") - 1.0).abs() < f64::EPSILON);
        assert!((parse_xft_dpi_scale("! Xft.dpi: 192\nXft.dpi: 144\n") - 1.5).abs() < f64::EPSILON);
        assert!((parse_xft_dpi_scale("*.dpi: 192\n") - 2.0).abs() < f64::EPSILON);
        // Out-of-range hostile DPI ignored.
        assert!((parse_xft_dpi_scale("Xft.dpi: 99999\n") - 1.0).abs() < f64::EPSILON);
        assert!((parse_xft_dpi_scale("Xft.dpi: NaN\n") - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn icccm_focus_models_and_terminal_size_increments_match_spec() {
        assert_eq!(
            X11FocusModel::from_icccm(Some(false), false),
            X11FocusModel::NoInput
        );
        assert_eq!(
            X11FocusModel::from_icccm(None, false),
            X11FocusModel::Passive
        );
        assert_eq!(
            X11FocusModel::from_icccm(Some(true), true),
            X11FocusModel::LocallyActive
        );
        assert_eq!(
            X11FocusModel::from_icccm(Some(false), true),
            X11FocusModel::GloballyActive
        );

        // Terminal with cell increments (8x16) and min != max MUST Tile (NOT Float)!
        let term = X11WindowSnapshot {
            window_types: vec![X11WindowType::Normal],
            size_hints: X11SizeHints {
                min_width: Some(16),
                min_height: Some(32),
                max_width: None,
                max_height: None,
                width_inc: Some(8),
                height_inc: Some(16),
                base_width: Some(4),
                base_height: Some(4),
            },
            ..X11WindowSnapshot::default()
        };
        assert!(!term.size_hints.is_fixed_size());
        assert_eq!(classify_x11_window(&term), WindowDecision::Tile);
    }
}
