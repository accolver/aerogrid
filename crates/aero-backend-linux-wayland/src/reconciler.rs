//! Shared pure Wayland reconciler: `KWin` `QUuid <-> PlatformWindowHandle` bijection,
//! `aero-classify::wayland` conversion, `250 ms` async-configure tracking, and reconnect state
//! replay cache (`TDD.md §8.3`, `R2-C1`).

use std::collections::BTreeMap;
use std::sync::Arc;

use aero_classify::WindowDecision;
use aero_classify::wayland::{
    WaylandCompositor, WaylandSizeBounds, WaylandWindowSnapshot, WaylandWindowType,
    classify_wayland_window_full,
};
use aero_platform::{
    CompiledKeymap, PlatformWindowHandle, Rect, RuntimeBackendConfig, SimInstant, TrayMenuState,
    WindowCreationInfo,
};

use crate::protocol::{GnomeWindowWire, KWinWindowWire};

/// Wayland client-commit settle ceiling (`250 ms` < Brain's `500 ms` `ASYNC_CONFIGURE` deadline).
pub const ASYNC_CONFIGURE_SETTLE_US: u64 = 250_000;

/// Stable bidirectional mapping between `KWin`'s string `QUuid` (`internalId`) and `AeroGrid`'s
/// `PlatformWindowHandle(u64)`.
#[derive(Debug, Default)]
pub struct KWinHandleBijection {
    next_id: u64,
    uuid_to_handle: BTreeMap<String, PlatformWindowHandle>,
    handle_to_uuid: BTreeMap<PlatformWindowHandle, String>,
}

impl KWinHandleBijection {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            next_id: 1,
            uuid_to_handle: BTreeMap::new(),
            handle_to_uuid: BTreeMap::new(),
        }
    }

    /// Returns the existing handle for `internal_id` or allocates a fresh monotonic handle.
    pub fn get_or_alloc(&mut self, internal_id: &str) -> PlatformWindowHandle {
        if let Some(&h) = self.uuid_to_handle.get(internal_id) {
            return h;
        }
        let h = PlatformWindowHandle(self.next_id);
        self.next_id = self.next_id.saturating_add(1).max(1);
        self.uuid_to_handle.insert(internal_id.to_owned(), h);
        self.handle_to_uuid.insert(h, internal_id.to_owned());
        h
    }

    #[must_use]
    pub fn handle_for(&self, internal_id: &str) -> Option<PlatformWindowHandle> {
        self.uuid_to_handle.get(internal_id).copied()
    }

    #[must_use]
    pub fn uuid_for(&self, handle: PlatformWindowHandle) -> Option<&str> {
        self.handle_to_uuid.get(&handle).map(String::as_str)
    }

    pub fn remove_uuid(&mut self, internal_id: &str) -> Option<PlatformWindowHandle> {
        let h = self.uuid_to_handle.remove(internal_id)?;
        let _ = self.handle_to_uuid.remove(&h);
        Some(h)
    }

    /// Prunes every tracked UUID not present in `live_uuids` (used on bridge reconnect, `R1-C4`).
    pub fn retain_uuids(&mut self, live_uuids: &std::collections::BTreeSet<&str>) {
        let stale: Vec<(String, PlatformWindowHandle)> = self
            .uuid_to_handle
            .iter()
            .filter(|(uuid, _)| !live_uuids.contains(uuid.as_str()))
            .map(|(uuid, &h)| (uuid.clone(), h))
            .collect();
        for (uuid, h) in stale {
            let _ = self.uuid_to_handle.remove(&uuid);
            let _ = self.handle_to_uuid.remove(&h);
        }
    }
}

/// Classifies a GNOME bridge wire window via `aero-classify::wayland` into [`WindowCreationInfo`].
///
/// Returns `None` for unmanaged / ignored windows (docks, popups, attached dialogs, desktop).
#[must_use]
pub fn classify_gnome_wire_window(w: &GnomeWindowWire) -> Option<WindowCreationInfo> {
    let raw_app_id = w
        .sandboxed_app_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| w.gtk_application_id.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&w.wm_class);
    let snap = WaylandWindowSnapshot {
        compositor: WaylandCompositor::GnomeMutter,
        app_id: raw_app_id.to_owned(),
        instance: (!w.wm_class_instance.is_empty()).then(|| w.wm_class_instance.clone()),
        wm_role: w.wm_role.clone().filter(|s| !s.is_empty()),
        title: w.title.clone(),
        window_type: parse_gnome_window_type(&w.window_type),
        is_xwayland: w.is_xwayland,
        is_internal_window: false,
        is_deleted: false,
        is_managed: true,
        is_override_redirect: w.is_override_redirect,
        is_transient: w.is_transient,
        is_modal: w.window_type == "modal_dialog",
        is_attached_dialog: w.is_attached_dialog,
        is_browser_extension: false,
        is_special_window: false,
        is_popup_window: false,
        is_normal_window: w.window_type == "normal" || w.window_type.is_empty(),
        is_skip_taskbar: w.is_skip_taskbar,
        is_skip_pager: false,
        is_skip_switcher: false,
        is_above: w.is_above,
        is_fullscreen: w.is_fullscreen,
        is_minimized: w.is_minimized,
        is_maximized: false,
        allows_resize: w.allows_resize,
        allows_move: w.allows_move,
        size_bounds: WaylandSizeBounds {
            min_width: w.min_width,
            min_height: w.min_height,
            max_width: w.max_width,
            max_height: w.max_height,
        },
        frame_width: w.frame.width,
        frame_height: w.frame.height,
        activities: Vec::new(),
        current_activity: None,
    };
    let cls = classify_wayland_window_full(&snap);
    let is_floating_default = match cls.base_decision {
        WindowDecision::Ignore | WindowDecision::Popup => return None,
        WindowDecision::Float => true,
        WindowDecision::Tile | WindowDecision::Fullscreen => false,
    };
    let app_id = cls.canonical_app_id;
    let app_name = if w.wm_class.is_empty() {
        app_id.clone()
    } else {
        w.wm_class.clone()
    };

    Some(WindowCreationInfo {
        handle: PlatformWindowHandle(w.window_id),
        pid: w.pid,
        process_start_time: 0,
        app_id,
        app_name,
        title: w.title.clone(),
        frame: w.frame,
        is_floating_default,
        is_rule_float: false,
        is_native_fullscreen: cls.is_fullscreen || w.is_fullscreen,
        is_minimized: w.is_minimized && w.hidden_by_aerogrid != Some(true),
        is_app_hidden: false,
        is_xwayland: w.is_xwayland,
    })
}

/// Classifies a KDE `KWin` wire window via `aero-classify::wayland` into [`WindowCreationInfo`].
///
/// Always drops `internal_window == true` (e.g., our own modal overlay QML Window, `R1-H8`).
#[must_use]
pub fn classify_kde_wire_window(
    handle: PlatformWindowHandle,
    w: &KWinWindowWire,
) -> Option<WindowCreationInfo> {
    classify_kde_with_extensions(handle, w, &std::collections::BTreeSet::new())
}

pub(crate) fn classify_kde_with_extensions(
    handle: PlatformWindowHandle,
    w: &KWinWindowWire,
    extensions: &std::collections::BTreeSet<String>,
) -> Option<WindowCreationInfo> {
    if w.internal_window {
        return None;
    }
    let raw_app_id = if w.desktop_file_name.is_empty() {
        w.resource_class.as_str()
    } else {
        w.desktop_file_name.as_str()
    };
    let window_type = if w.dock {
        WaylandWindowType::Dock
    } else if w.desktop_window {
        WaylandWindowType::Desktop
    } else if w.osd {
        WaylandWindowType::Osd
    } else if w.notification {
        WaylandWindowType::Notification
    } else if w.splash {
        WaylandWindowType::Splash
    } else if w.dialog {
        WaylandWindowType::Dialog
    } else if w.utility {
        WaylandWindowType::Utility
    } else {
        WaylandWindowType::Normal
    };

    let snap = WaylandWindowSnapshot {
        compositor: WaylandCompositor::KdeKwin,
        app_id: raw_app_id.to_owned(),
        instance: (!w.resource_name.is_empty()).then(|| w.resource_name.clone()),
        wm_role: w.wm_role.clone().filter(|s| !s.is_empty()),
        title: w.title.clone(),
        window_type,
        is_xwayland: w.is_xwayland,
        is_internal_window: w.internal_window,
        is_deleted: false,
        is_managed: true,
        is_override_redirect: false,
        is_transient: w.transient,
        is_modal: false,
        is_attached_dialog: false,
        is_browser_extension: extensions.contains(
            &aero_classify::wayland::canonicalize_wayland_app_id(raw_app_id),
        ),
        is_special_window: w.special_window,
        is_popup_window: w.popup_window,
        is_normal_window: w.normal_window,
        is_skip_taskbar: w.skip_taskbar,
        is_skip_pager: false,
        is_skip_switcher: false,
        is_above: w.is_above,
        is_fullscreen: w.full_screen,
        is_minimized: w.minimized,
        is_maximized: false,
        allows_resize: w.resizeable,
        allows_move: w.moveable,
        size_bounds: WaylandSizeBounds {
            min_width: w.min_width,
            min_height: w.min_height,
            max_width: w.max_width,
            max_height: w.max_height,
        },
        frame_width: w.frame.width,
        frame_height: w.frame.height,
        activities: w.activities.clone(),
        current_activity: w.current_activity.clone().filter(|s| !s.is_empty()),
    };
    let cls = classify_wayland_window_full(&snap);
    let is_floating_default = match cls.base_decision {
        WindowDecision::Ignore | WindowDecision::Popup => return None,
        WindowDecision::Float => true,
        WindowDecision::Tile | WindowDecision::Fullscreen => false,
    };
    let app_id = cls.canonical_app_id;
    let app_name = if w.resource_class.is_empty() {
        app_id.clone()
    } else {
        w.resource_class.clone()
    };

    Some(WindowCreationInfo {
        handle,
        pid: w.pid,
        process_start_time: 0,
        app_id,
        app_name,
        title: w.title.clone(),
        frame: w.frame,
        is_floating_default,
        is_rule_float: cls.is_rule_float,
        is_native_fullscreen: cls.is_fullscreen || w.full_screen,
        is_minimized: w.minimized && w.hidden_by_aerogrid != Some(true),
        is_app_hidden: false,
        is_xwayland: w.is_xwayland,
    })
}

fn parse_gnome_window_type(raw: &str) -> WaylandWindowType {
    match raw {
        "normal" | "" => WaylandWindowType::Normal,
        "dialog" => WaylandWindowType::Dialog,
        "modal_dialog" => WaylandWindowType::ModalDialog,
        "utility" => WaylandWindowType::Utility,
        "splash" => WaylandWindowType::Splash,
        "dock" => WaylandWindowType::Dock,
        "desktop" => WaylandWindowType::Desktop,
        "menu" => WaylandWindowType::Menu,
        "dropdown_menu" => WaylandWindowType::DropdownMenu,
        "popup_menu" => WaylandWindowType::PopupMenu,
        "tooltip" => WaylandWindowType::Tooltip,
        "combo_box" => WaylandWindowType::ComboBox,
        "dnd" => WaylandWindowType::Dnd,
        "osd" => WaylandWindowType::Osd,
        "applet_popup" => WaylandWindowType::AppletPopup,
        "toolbar" => WaylandWindowType::Toolbar,
        "notification" => WaylandWindowType::Notification,
        "critical_notification" => WaylandWindowType::CriticalNotification,
        "override_other" => WaylandWindowType::OverrideOther,
        other => WaylandWindowType::Other(other.to_owned()),
    }
}

/// Pending async-configure expectation tracked by the Wayland backend (`250 ms` settle ceiling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingConfigure {
    pub tx_gen: u64,
    pub target_rect: Rect,
    pub last_observed_rect: Option<Rect>,
    pub deadline: SimInstant,
}

/// Tracks Wayland `xdg_toplevel.configure` -> commit convergence within `250 ms` (`TDD.md §8.3`).
#[derive(Debug, Default)]
pub struct AsyncConfigureTracker {
    in_flight: BTreeMap<PlatformWindowHandle, PendingConfigure>,
}

impl AsyncConfigureTracker {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            in_flight: BTreeMap::new(),
        }
    }

    pub fn arm(
        &mut self,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        target_rect: Rect,
        initial_observed: impl Into<Option<Rect>>,
        now: SimInstant,
    ) {
        self.in_flight.insert(
            handle,
            PendingConfigure {
                tx_gen,
                target_rect,
                last_observed_rect: initial_observed.into(),
                deadline: now.saturating_add_us(ASYNC_CONFIGURE_SETTLE_US),
            },
        );
    }

    /// Updates observed rect; returns `Some((tx_gen, observed))` immediately if converged within `tol`.
    pub fn observe(
        &mut self,
        handle: PlatformWindowHandle,
        observed: Rect,
        tolerance: i32,
    ) -> Option<(u64, Rect)> {
        let entry = self.in_flight.get_mut(&handle)?;
        entry.last_observed_rect = Some(observed);
        let tol_u = tolerance.unsigned_abs();
        let converged = entry.target_rect.x.abs_diff(observed.x) <= tol_u
            && entry.target_rect.y.abs_diff(observed.y) <= tol_u
            && entry.target_rect.width.abs_diff(observed.width) <= tol_u
            && entry.target_rect.height.abs_diff(observed.height) <= tol_u;
        if converged {
            let done = self.in_flight.remove(&handle)?;
            Some((done.tx_gen, observed))
        } else {
            None
        }
    }

    /// Always disarm at 250 ms. Silence leaves Brain's own deadline in charge.
    pub fn expire(&mut self, now: SimInstant) -> Vec<(PlatformWindowHandle, u64, Rect)> {
        self.expire_with_silence(now, |_, _| {})
    }

    pub(crate) fn expire_with_silence(
        &mut self,
        now: SimInstant,
        mut silent: impl FnMut(PlatformWindowHandle, u64),
    ) -> Vec<(PlatformWindowHandle, u64, Rect)> {
        let expired: Vec<PlatformWindowHandle> = self
            .in_flight
            .iter()
            .filter_map(|(&h, p)| (now >= p.deadline).then_some(h))
            .collect();
        let mut out = Vec::with_capacity(expired.len());
        for h in expired {
            if let Some(p) = self.in_flight.remove(&h) {
                if let Some(rect) = p.last_observed_rect {
                    out.push((h, p.tx_gen, rect));
                } else {
                    silent(h, p.tx_gen);
                }
            }
        }
        out
    }

    pub fn remove(&mut self, handle: PlatformWindowHandle) {
        let _ = self.in_flight.remove(&handle);
    }

    /// Retire only expectations superseded by this acknowledgement.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn remove_through(&mut self, handle: PlatformWindowHandle, tx_gen: u64) {
        if self
            .in_flight
            .get(&handle)
            .is_some_and(|p| p.tx_gen <= tx_gen)
        {
            self.remove(handle);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn reconcile_snapshot(&mut self, live: impl Fn(PlatformWindowHandle) -> bool) {
        self.in_flight.retain(|&handle, pending| {
            pending.last_observed_rect = None;
            live(handle)
        });
    }

    pub fn clear(&mut self) {
        self.in_flight.clear();
    }

    /// Returns `true` iff `handle` currently has an armed configure expectation matching `tx_gen`.
    #[must_use]
    pub fn is_armed_for(&self, handle: PlatformWindowHandle, tx_gen: u64) -> bool {
        self.in_flight
            .get(&handle)
            .is_some_and(|p| p.tx_gen == tx_gen)
    }

    /// Returns the earliest pending settle deadline (in microseconds) if any configure is armed.
    #[must_use]
    pub fn next_deadline_us(&self) -> Option<u64> {
        self.in_flight.values().map(|p| p.deadline.0).min()
    }
}

/// Cached backend-side state replayed immediately on every bridge reconnect (`R2-C1`).
#[derive(Debug, Clone, Default)]
pub struct BridgeReconnectCache {
    pub active_bindings: Option<(String, Arc<CompiledKeymap>)>,
    pub tray_state: Option<TrayMenuState>,
    pub runtime_config: RuntimeBackendConfig,
    pub refresh_pending: bool,
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn kwin_bijection_allocates_stable_handles_and_cleans_up() {
        let mut bij = KWinHandleBijection::new();
        let h1 = bij.get_or_alloc("{1111}");
        let h2 = bij.get_or_alloc("{2222}");
        assert_eq!(bij.get_or_alloc("{1111}"), h1);
        assert_ne!(h1, h2);
        assert_eq!(bij.uuid_for(h1), Some("{1111}"));
        assert_eq!(bij.remove_uuid("{1111}"), Some(h1));
        assert_eq!(bij.handle_for("{1111}"), None);
    }

    fn kde_window() -> KWinWindowWire {
        KWinWindowWire {
            internal_id: "{modal}".to_owned(),
            pid: 100,
            resource_class: "kwin".to_owned(),
            resource_name: "modal".to_owned(),
            desktop_file_name: String::new(),
            title: String::new(),
            normal_window: true,
            dialog: false,
            utility: false,
            popup_window: false,
            special_window: false,
            splash: false,
            dock: false,
            desktop_window: false,
            notification: false,
            osd: false,
            skip_taskbar: false,
            internal_window: true,
            transient: false,
            moveable: true,
            resizeable: true,
            full_screen: false,
            minimized: false,
            hidden_by_aerogrid: None,
            is_xwayland: false,
            activities: Vec::new(),
            current_activity: None,
            wm_role: None,
            is_above: false,
            min_width: None,
            min_height: None,
            max_width: None,
            max_height: None,
            frame: Rect::new(0, 0, 1, 1),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kde_installed_extensions_float_but_browser_and_pwa_tile() {
        let home = tempfile::tempdir().expect("home");
        let config = home.path().join(".config");
        let id = "nngceckbapebfimnlniiiahkandclblb";
        let browsers = [
            ("brave", "BraveSoftware/Brave-Browser", "com.brave.Browser"),
            ("chrome", "google-chrome", "com.google.Chrome"),
            ("chromium", "chromium", "org.chromium.Chromium"),
            ("msedge", "microsoft-edge", "com.microsoft.Edge"),
        ];
        for (_, dir, package) in browsers {
            let flat = home.path().join(format!(".var/app/{package}/config"));
            for (root, profile) in [(&config, "Default"), (&flat, "Profile 1")] {
                std::fs::create_dir_all(root.join(dir).join(profile).join("Extensions").join(id))
                    .expect("extension");
            }
        }
        let index = crate::kde::extensions::scan(home.path(), &config);
        let mut w = kde_window();
        w.internal_window = false;
        w.frame = Rect::new(0, 0, 500, 600);
        let classify =
            |w: &KWinWindowWire| classify_kde_with_extensions(PlatformWindowHandle(1), w, &index);
        for (browser, _, package) in browsers {
            for (app, floating) in [
                (format!("{browser}-{id}-Default"), true),
                (
                    format!("{package}.flextop.{browser}-{id}-Profile_1.desktop"),
                    true,
                ),
                (format!("{package}.flextop.{browser}-{id}-Default"), false),
                (format!("{browser}-{id}-Profile_1"), false),
                (
                    format!("{browser}-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-Default"),
                    false,
                ),
                (package.to_owned(), false),
            ] {
                w.desktop_file_name.clone_from(&app);
                assert_eq!(
                    classify(&w).expect("managed").is_floating_default,
                    floating,
                    "{app}"
                );
            }
        }
        w.desktop_file_name = format!("org.chromium.Chromium.flextop.chrome-{id}-Profile_1");
        assert!(
            classify(&w)
                .expect("Chromium chrome prefix")
                .is_floating_default
        );
        w.desktop_file_name.clear();
        w.resource_class = format!("brave-{id}-Default");
        w.full_screen = true;
        let info = classify(&w).expect("fullscreen");
        assert!(info.is_native_fullscreen && info.is_floating_default);
        w.popup_window = true;
        assert!(classify(&w).is_none());
    }

    #[test]
    fn kde_dialog_evidence_excludes_steam_from_title_overrides() {
        let mut w = kde_window();
        w.internal_window = false;
        w.resource_class = "steam".into();
        w.title = "Friends List".into();
        w.frame = Rect::new(0, 0, 500, 700);
        let handle = PlatformWindowHandle(1);
        assert!(
            classify_kde_wire_window(handle, &w)
                .expect("friends")
                .is_rule_float
        );
        w.dialog = true;
        let modal = classify_kde_wire_window(handle, &w).expect("modal");
        assert!(modal.is_floating_default && !modal.is_rule_float);
    }

    #[test]
    fn kde_classifier_drops_internal_overlay_window() {
        let mut bij = KWinHandleBijection::new();
        let h = bij.get_or_alloc("{modal}");
        let w = kde_window();
        assert!(classify_kde_wire_window(h, &w).is_none());

        // Inactive KDE Activity MUST be ignored when `current_activity` is plumbed (`R2-H4`, `R1-H3`)!
        let mut inactive = w.clone();
        inactive.internal_window = false;
        inactive.activities = vec!["act-other".to_owned()];
        inactive.current_activity = Some("act-current".to_owned());
        inactive.frame = Rect::new(0, 0, 800, 600);
        assert!(classify_kde_wire_window(h, &inactive).is_none());

        // Fixed-size (`min == max`) or `!moveable` window MUST float (`R2-H4`)!
        let mut fixed = w;
        fixed.internal_window = false;
        fixed.min_width = Some(320);
        fixed.max_width = Some(320);
        fixed.min_height = Some(240);
        fixed.max_height = Some(240);
        fixed.frame = Rect::new(0, 0, 320, 240);
        let cls = classify_kde_wire_window(h, &fixed).expect("fixed window managed");
        assert!(cls.is_floating_default);

        // GNOME `dropdown_menu` / `tooltip` / `override_other` MUST be ignored (`R2-H4`)!
        let overlay = GnomeWindowWire {
            window_id: 99,
            pid: 500,
            wm_class: "App".to_owned(),
            wm_class_instance: "app".to_owned(),
            gtk_application_id: None,
            sandboxed_app_id: None,
            title: String::new(),
            window_type: "tooltip".to_owned(),
            is_transient: false,
            is_attached_dialog: false,
            is_skip_taskbar: false,
            is_override_redirect: false,
            allows_move: true,
            allows_resize: true,
            is_fullscreen: false,
            is_minimized: false,
            hidden_by_aerogrid: None,
            is_xwayland: false,
            wm_role: None,
            is_above: false,
            min_width: None,
            min_height: None,
            max_width: None,
            max_height: None,
            frame: Rect::new(10, 10, 120, 30),
        };
        assert!(classify_gnome_wire_window(&overlay).is_none());
    }

    #[test]
    fn hide_ack_retires_matching_and_older_configures_only() {
        let mut tracker = AsyncConfigureTracker::new();
        let target = Rect::new(0, 0, 960, 1080);
        let observed = Rect::new(0, 0, 400, 400);
        for generation in [10, 11, 12] {
            let handle = PlatformWindowHandle(generation);
            tracker.arm(handle, generation, target, observed, SimInstant(0));
            tracker.remove_through(handle, 11);
        }
        assert_eq!(
            tracker.expire(SimInstant(250_000)),
            vec![(PlatformWindowHandle(12), 12, observed)]
        );
    }

    #[test]
    fn silent_successor_expires_without_inheriting_a_readback() {
        let mut tracker = AsyncConfigureTracker::new();
        let h = PlatformWindowHandle(1);
        let target = Rect::new(0, 0, 960, 1080);
        tracker.arm(h, 10, target, None, SimInstant(0));
        assert_eq!(tracker.observe(h, Rect::new(0, 0, 800, 600), 2), None);
        tracker.arm(h, 11, target, None, SimInstant(100));
        tracker.remove_through(h, 10);
        assert_eq!(tracker.expire(SimInstant(250_000)), []);
        assert!(tracker.is_armed_for(h, 11));
        assert_eq!(tracker.expire(SimInstant(250_100)), []);
        assert_eq!(tracker.next_deadline_us(), None);
    }

    #[test]
    fn async_configure_tracker_converges_early_and_expires_at_250ms() {
        let mut tracker = AsyncConfigureTracker::new();
        let h1 = PlatformWindowHandle(1);
        let h2 = PlatformWindowHandle(2);
        let target = Rect::new(0, 0, 960, 1080);

        tracker.arm(h1, 10, target, Rect::new(0, 0, 500, 500), SimInstant(0));
        tracker.arm(h2, 11, target, Rect::new(0, 0, 400, 400), SimInstant(0));

        assert_eq!(
            tracker.observe(h1, Rect::new(1, 0, 960, 1079), 2),
            Some((10, Rect::new(1, 0, 960, 1079)))
        );
        assert_eq!(tracker.expire(SimInstant(249_999)), Vec::new());
        assert_eq!(
            tracker.expire(SimInstant(250_000)),
            vec![(h2, 11, Rect::new(0, 0, 400, 400))]
        );
    }
}
