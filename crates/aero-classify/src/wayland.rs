//! Pure, zero-FFI Linux Wayland (GNOME Mutter & KDE Plasma 6 `KWin`) window classifier
//! (`TDD.md §8.3, §12.1 L2`).
//!
//! Operates strictly against abstract compositor snapshots so all `fixtures/wayland-dumps/`
//! regression fixtures run identically on Linux, macOS, and Windows CI without compositor FFI.

use serde::{Deserialize, Serialize};

use crate::WindowDecision;

/// Upper threshold above which Wayland/KWin `max_size` bounds represent "unconstrained"
/// (`KWin` commonly reports `INT_MAX` or `16_777_215`; `xdg_toplevel` reports `0`).
pub const UNCONSTRAINED_MAX_DIM: u32 = 1_000_000;

/// Wayland compositor bridge source for a window snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaylandCompositor {
    GnomeMutter,
    KdeKwin,
}

/// Normalized Wayland/compositor window role/type across GNOME `Meta.WindowType` and `KWin` `Window`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaylandWindowType {
    #[default]
    Normal,
    Dialog,
    ModalDialog,
    Utility,
    Toolbar,
    Splash,
    Menu,
    DropdownMenu,
    PopupMenu,
    Tooltip,
    Notification,
    CriticalNotification,
    ComboBox,
    Dnd,
    Dock,
    Desktop,
    Osd,
    AppletPopup,
    OverrideOther,
    Other(String),
}

impl WaylandWindowType {
    /// Returns `true` for compositor overlays, panels, menus, and popups that must be ignored.
    #[must_use]
    pub const fn is_ignored_overlay(&self) -> bool {
        matches!(
            self,
            Self::Menu
                | Self::DropdownMenu
                | Self::PopupMenu
                | Self::Tooltip
                | Self::Notification
                | Self::CriticalNotification
                | Self::ComboBox
                | Self::Dnd
                | Self::Dock
                | Self::Desktop
                | Self::Osd
                | Self::AppletPopup
                | Self::OverrideOther
        )
    }

    /// Returns `true` for managed window types that default to floating instead of tiling.
    #[must_use]
    pub const fn is_floating_type(&self) -> bool {
        matches!(
            self,
            Self::Dialog | Self::ModalDialog | Self::Utility | Self::Toolbar | Self::Splash
        )
    }
}

/// Optional min/max window size constraints advertised by `xdg_toplevel` / `KWin` / `XWayland`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct WaylandSizeBounds {
    #[serde(default)]
    pub min_width: Option<u32>,
    #[serde(default)]
    pub min_height: Option<u32>,
    #[serde(default)]
    pub max_width: Option<u32>,
    #[serde(default)]
    pub max_height: Option<u32>,
}

impl WaylandSizeBounds {
    /// Returns `true` iff both width and height are locked to finite positive fixed dimensions.
    ///
    /// Ignores `0` (`xdg_toplevel` unconstrained sentinel) and values `>= UNCONSTRAINED_MAX_DIM`
    /// (`KWin` `INT_MAX` unconstrained sentinel, `v0.5.0 H10`).
    #[must_use]
    pub const fn is_fixed_size(self) -> bool {
        matches!(
            (self.min_width, self.max_width, self.min_height, self.max_height),
            (Some(min_w), Some(max_w), Some(min_h), Some(max_h))
                if min_w > 0
                    && min_h > 0
                    && max_w > 0
                    && max_h > 0
                    && max_w < UNCONSTRAINED_MAX_DIM
                    && max_h < UNCONSTRAINED_MAX_DIM
                    && min_w == max_w
                    && min_h == max_h
        )
    }
}

const fn default_true() -> bool {
    true
}

/// Complete, pure compositor attribute snapshot used for offline and live Wayland classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct WaylandWindowSnapshot {
    pub compositor: WaylandCompositor,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub instance: Option<String>,
    #[serde(default)]
    pub wm_role: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub window_type: WaylandWindowType,
    /// `true` when backed by `XWayland` (`Meta.WindowClientType.X11` / `KWin` `x11Window`).
    #[serde(default)]
    pub is_xwayland: bool,
    /// `true` for `KWin` internal compositor surfaces (e.g., QML modal overlay / OSD).
    #[serde(default)]
    pub is_internal_window: bool,
    #[serde(default)]
    pub is_deleted: bool,
    #[serde(default = "default_true")]
    pub is_managed: bool,
    #[serde(default)]
    pub is_override_redirect: bool,
    #[serde(default)]
    pub is_transient: bool,
    #[serde(default)]
    pub is_modal: bool,
    /// GNOME `Meta.Window.is_attached_dialog()` (GTK4/Libadwaita modal sheet welded to parent).
    #[serde(default)]
    pub is_attached_dialog: bool,
    /// The KDE backend confirmed the app ID against this browser profile's extensions.
    #[serde(default)]
    pub is_browser_extension: bool,
    /// `KWin` `window.specialWindow`.
    #[serde(default)]
    pub is_special_window: bool,
    /// `KWin` `window.popupWindow`.
    #[serde(default)]
    pub is_popup_window: bool,
    /// `KWin` `window.normalWindow` (defaults `true` on GNOME where `window_type` carries role).
    #[serde(default = "default_true")]
    pub is_normal_window: bool,
    #[serde(default)]
    pub is_skip_taskbar: bool,
    #[serde(default)]
    pub is_skip_pager: bool,
    #[serde(default)]
    pub is_skip_switcher: bool,
    #[serde(default)]
    pub is_above: bool,
    #[serde(default)]
    pub is_fullscreen: bool,
    #[serde(default)]
    pub is_minimized: bool,
    #[serde(default)]
    pub is_maximized: bool,
    #[serde(default = "default_true")]
    pub allows_resize: bool,
    #[serde(default = "default_true")]
    pub allows_move: bool,
    #[serde(default)]
    pub size_bounds: WaylandSizeBounds,
    #[serde(default)]
    pub frame_width: i32,
    #[serde(default)]
    pub frame_height: i32,
    /// `KWin` `window.activities` (`[]` means present on **all** activities in Plasma 6!).
    #[serde(default)]
    pub activities: Vec<String>,
    /// `KWin` `KWin.Workspace.currentActivity` (if known).
    #[serde(default)]
    pub current_activity: Option<String>,
}

impl Default for WaylandWindowSnapshot {
    fn default() -> Self {
        Self {
            compositor: WaylandCompositor::GnomeMutter,
            app_id: String::new(),
            instance: None,
            wm_role: None,
            title: String::new(),
            window_type: WaylandWindowType::Normal,
            is_xwayland: false,
            is_internal_window: false,
            is_deleted: false,
            is_managed: true,
            is_override_redirect: false,
            is_transient: false,
            is_modal: false,
            is_attached_dialog: false,
            is_browser_extension: false,
            is_special_window: false,
            is_popup_window: false,
            is_normal_window: true,
            is_skip_taskbar: false,
            is_skip_pager: false,
            is_skip_switcher: false,
            is_above: false,
            is_fullscreen: false,
            is_minimized: false,
            is_maximized: false,
            allows_resize: true,
            allows_move: true,
            size_bounds: WaylandSizeBounds::default(),
            frame_width: 800,
            frame_height: 600,
            activities: Vec::new(),
            current_activity: None,
        }
    }
}

/// Full Wayland classification keeping orthogonal `base_decision` separate from `is_fullscreen`
/// so exiting native fullscreen restores a floating dialog back to `Float` (not `Tile`, `H10`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WaylandWindowClassification {
    pub base_decision: WindowDecision,
    /// Only a soft placement preference, never a modal or constrained window.
    #[serde(default)]
    pub is_rule_float: bool,
    pub is_fullscreen: bool,
    pub canonical_app_id: String,
}

impl WaylandWindowClassification {
    fn ignored(canonical_app_id: String) -> Self {
        Self {
            base_decision: WindowDecision::Ignore,
            is_rule_float: false,
            is_fullscreen: false,
            canonical_app_id,
        }
    }

    /// Effective startup placement decision combining `base_decision` and `is_fullscreen`.
    #[must_use]
    pub const fn effective_decision(&self) -> WindowDecision {
        if self.base_decision.is_managed() && self.is_fullscreen {
            WindowDecision::Fullscreen
        } else {
            self.base_decision
        }
    }
}

/// Normalizes a Wayland `app_id` / `desktopFileName` / `wm_class` by trimming whitespace and
/// stripping an optional trailing `.desktop` suffix for consistent `%{app-id}` matching (`H10`).
#[must_use]
pub fn canonicalize_wayland_app_id(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_suffix(".desktop")
        .unwrap_or(trimmed)
        .to_owned()
}

/// Classifies a Wayland window snapshot, returning orthogonal base decision, fullscreen flag,
/// and canonicalized app ID (`TDD.md §8.3`, `v0.5.0 H10`).
#[must_use]
pub fn classify_wayland_window_full(
    snapshot: &WaylandWindowSnapshot,
) -> WaylandWindowClassification {
    let canonical_app_id = canonicalize_wayland_app_id(&snapshot.app_id);

    // Stage 1: Hard ignores (deleted, unmanaged, compositor internal surfaces, overlays, popups).
    if snapshot.is_deleted
        || !snapshot.is_managed
        || snapshot.is_internal_window
        || snapshot.is_override_redirect
        || snapshot.is_popup_window
        || snapshot.is_special_window
        || (canonical_app_id.eq_ignore_ascii_case("kwin_wayland")
            && snapshot.title.trim().is_empty())
        || snapshot.window_type.is_ignored_overlay()
    {
        return WaylandWindowClassification::ignored(canonical_app_id);
    }

    // Ignore 1×1 XWayland/helper surfaces (Steam/Chromium invisible message/helper windows).
    // Native Wayland windows before `first-frame` may report 0×0 transiently, so only filter
    // 0×0 on XWayland or explicit 1×1 surfaces on either protocol.
    let tiny_xwayland = snapshot.is_xwayland
        && snapshot.frame_width >= 0
        && snapshot.frame_height >= 0
        && (snapshot.frame_width <= 1 || snapshot.frame_height <= 1);
    let explicit_1px_helper = (snapshot.frame_width == 1 && snapshot.frame_height <= 1)
        || (snapshot.frame_height == 1 && snapshot.frame_width <= 1);
    if tiny_xwayland || explicit_1px_helper {
        return WaylandWindowClassification::ignored(canonical_app_id);
    }

    // KDE Plasma 6 activity scoping (`v0.5.0 H10`): empty `activities` means ALL activities!
    // Only ignore when `activities` is explicitly non-empty and excludes `current_activity`.
    if snapshot.compositor == WaylandCompositor::KdeKwin
        && !snapshot.activities.is_empty()
        && let Some(cur) = snapshot
            .current_activity
            .as_deref()
            .filter(|s| !s.is_empty())
        && !snapshot.activities.iter().any(|a| a == cur)
    {
        return WaylandWindowClassification::ignored(canonical_app_id);
    }

    // Plasma shell & KRunner overlays that occasionally report `normalWindow` or `Other`.
    let app_lower = canonical_app_id.to_ascii_lowercase();
    if is_plasma_shell_overlay(&app_lower, snapshot) {
        return WaylandWindowClassification::ignored(canonical_app_id);
    }

    // Stage 2: Default-floating heuristics (dialogs, attached sheets, transients, fixed-size, PiP).
    let requires_float = snapshot.is_attached_dialog
        || snapshot.is_modal
        || snapshot.is_transient
        || snapshot.window_type.is_floating_type()
        || !snapshot.allows_resize
        || !snapshot.allows_move
        || snapshot.size_bounds.is_fixed_size()
        || is_picture_in_picture(&app_lower, snapshot)
        || (snapshot.compositor == WaylandCompositor::KdeKwin && !snapshot.is_normal_window)
        || !matches!(snapshot.window_type, WaylandWindowType::Normal);
    let is_rule_float = !requires_float
        && snapshot.compositor == WaylandCompositor::KdeKwin
        && (snapshot.is_browser_extension
            || (canonical_app_id == "steam" && snapshot.title == "Friends List"));
    let base_decision = if requires_float || is_rule_float {
        WindowDecision::Float
    } else {
        WindowDecision::Tile
    };

    WaylandWindowClassification {
        base_decision,
        is_rule_float,
        is_fullscreen: snapshot.is_fullscreen,
        canonical_app_id,
    }
}

/// Convenience wrapper returning the effective [`WindowDecision`] for a Wayland snapshot.
#[must_use]
pub fn classify_wayland_window(snapshot: &WaylandWindowSnapshot) -> WindowDecision {
    classify_wayland_window_full(snapshot).effective_decision()
}

fn is_plasma_shell_overlay(app_lower: &str, snapshot: &WaylandWindowSnapshot) -> bool {
    if matches!(app_lower, "org.kde.krunner" | "krunner")
        && (snapshot.is_skip_taskbar || snapshot.is_above || !snapshot.allows_resize)
    {
        return true;
    }
    if matches!(app_lower, "org.kde.plasmashell" | "plasmashell")
        && (snapshot.is_skip_taskbar || snapshot.is_above || !snapshot.is_normal_window)
    {
        return true;
    }
    false
}

fn is_picture_in_picture(app_lower: &str, snapshot: &WaylandWindowSnapshot) -> bool {
    if snapshot
        .wm_role
        .as_deref()
        .is_some_and(|r| r.eq_ignore_ascii_case("PictureInPicture"))
    {
        return true;
    }
    let trimmed = snapshot.title.trim();
    let title_is_pip = trimmed.eq_ignore_ascii_case("picture-in-picture")
        || trimmed.eq_ignore_ascii_case("picture in picture");
    if !title_is_pip {
        return false;
    }
    snapshot.is_above
        || app_lower.contains("firefox")
        || app_lower.contains("librewolf")
        || app_lower.contains("floorp")
        || app_lower.contains("zen")
        || app_lower.contains("chromium")
        || app_lower.contains("chrome")
        || app_lower.contains("brave")
        || app_lower.contains("edge")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_rules_cannot_force_a_dialog_or_fixed_window_into_tiling() {
        let friends = WaylandWindowSnapshot {
            compositor: WaylandCompositor::KdeKwin,
            app_id: "steam".into(),
            title: "Friends List".into(),
            ..Default::default()
        };
        assert!(classify_wayland_window_full(&friends).is_rule_float);
        for mut snapshot in [
            WaylandWindowSnapshot {
                is_modal: true,
                ..friends.clone()
            },
            WaylandWindowSnapshot {
                is_transient: true,
                ..friends.clone()
            },
            WaylandWindowSnapshot {
                allows_resize: false,
                ..friends.clone()
            },
            WaylandWindowSnapshot {
                window_type: WaylandWindowType::Dialog,
                ..friends.clone()
            },
            WaylandWindowSnapshot {
                size_bounds: WaylandSizeBounds {
                    min_width: Some(500),
                    max_width: Some(500),
                    min_height: Some(400),
                    max_height: Some(400),
                },
                ..friends
            },
        ] {
            for extension in [false, true] {
                snapshot.is_browser_extension = extension;
                let result = classify_wayland_window_full(&snapshot);
                assert_eq!(result.base_decision, WindowDecision::Float);
                assert!(!result.is_rule_float);
            }
        }
    }

    #[test]
    fn steam_friends_does_not_float_other_normal_windows() {
        use WaylandCompositor::{GnomeMutter, KdeKwin};
        for (compositor, app, title) in [
            (KdeKwin, "steam", "Steam"),
            (KdeKwin, "steam", "Friends List Settings"),
            (KdeKwin, "other", "Friends List"),
            (GnomeMutter, "steam", "Friends List"),
        ] {
            let snapshot = WaylandWindowSnapshot {
                compositor,
                app_id: app.to_owned(),
                title: title.to_owned(),
                ..Default::default()
            };
            assert_eq!(classify_wayland_window(&snapshot), WindowDecision::Tile);
        }
    }

    #[test]
    fn canonicalize_strips_desktop_suffix_and_whitespace() {
        assert_eq!(
            canonicalize_wayland_app_id("  org.mozilla.firefox.desktop "),
            "org.mozilla.firefox"
        );
        assert_eq!(
            canonicalize_wayland_app_id("com.mitchellh.ghostty"),
            "com.mitchellh.ghostty"
        );
    }

    #[test]
    fn size_bounds_ignores_zero_and_int_max_unconstrained_sentinels() {
        assert!(
            !WaylandSizeBounds {
                min_width: Some(0),
                max_width: Some(0),
                min_height: Some(0),
                max_height: Some(0),
            }
            .is_fixed_size()
        );
        assert!(
            !WaylandSizeBounds {
                min_width: Some(16_777_215),
                max_width: Some(16_777_215),
                min_height: Some(16_777_215),
                max_height: Some(16_777_215),
            }
            .is_fixed_size()
        );
        assert!(
            WaylandSizeBounds {
                min_width: Some(360),
                max_width: Some(360),
                min_height: Some(480),
                max_height: Some(480),
            }
            .is_fixed_size()
        );
    }

    #[test]
    fn kde_empty_activities_means_all_activities_and_tiles_normally() {
        let snap = WaylandWindowSnapshot {
            compositor: WaylandCompositor::KdeKwin,
            app_id: "org.kde.konsole.desktop".to_owned(),
            title: "zsh".to_owned(),
            activities: Vec::new(),
            current_activity: Some("act-1".to_owned()),
            ..WaylandWindowSnapshot::default()
        };
        let res = classify_wayland_window_full(&snap);
        assert_eq!(res.base_decision, WindowDecision::Tile);
        assert_eq!(res.canonical_app_id, "org.kde.konsole");
    }

    #[test]
    fn fullscreen_floating_dialog_preserves_float_base_decision() {
        let snap = WaylandWindowSnapshot {
            compositor: WaylandCompositor::GnomeMutter,
            app_id: "org.gnome.Nautilus".to_owned(),
            title: "Preview".to_owned(),
            window_type: WaylandWindowType::Dialog,
            is_fullscreen: true,
            ..WaylandWindowSnapshot::default()
        };
        let res = classify_wayland_window_full(&snap);
        assert_eq!(res.base_decision, WindowDecision::Float);
        assert_eq!(res.effective_decision(), WindowDecision::Fullscreen);
    }
}
