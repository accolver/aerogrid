//! Bounded `<= 1.0 s` Session D-Bus compositor auto-detection (`TDD.md §8.3`, `R2-H6`).
//!
//! Strictly avoids spawning `gdbus` or relying on spoofable `$XDG_CURRENT_DESKTOP` alone:
//! queries `org.freedesktop.DBus.NameHasOwner` directly on the user's Session D-Bus for
//! `org.gnome.Shell` and `org.kde.KWin`.

use std::time::Duration;

use zbus::Connection;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;

use crate::WaylandBackendKind;

/// Hard upper bound on startup Session D-Bus auto-detection (`1.0 s`, `TDD.md §8.3`).
pub const SESSION_DETECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Well-known D-Bus name owned by GNOME Shell.
pub const GNOME_SHELL_BUS_NAME: &str = "org.gnome.Shell";
/// Well-known D-Bus name owned by KDE Plasma `KWin`.
pub const KDE_KWIN_BUS_NAME: &str = "org.kde.KWin";

/// Probes the active user Session D-Bus (bounded to `SESSION_DETECT_TIMEOUT`) for GNOME Shell
/// or KDE `KWin` ownership (`TDD.md §8.3`).
pub async fn detect_wayland_compositor() -> Option<WaylandBackendKind> {
    let probe = async {
        let conn = Connection::session().await.ok()?;
        detect_wayland_compositor_on_conn(&conn, GNOME_SHELL_BUS_NAME, KDE_KWIN_BUS_NAME).await
    };
    tokio::time::timeout(SESSION_DETECT_TIMEOUT, probe)
        .await
        .ok()
        .flatten()
}

/// Probes an existing D-Bus [`Connection`] for `gnome_bus_name` and `kde_bus_name`.
///
/// Injectable bus names allow `dbus-run-session` integration tests to verify real D-Bus
/// `NameHasOwner` detection without running a full desktop compositor.
pub async fn detect_wayland_compositor_on_conn(
    conn: &Connection,
    gnome_bus_name: &str,
    kde_bus_name: &str,
) -> Option<WaylandBackendKind> {
    let proxy = DBusProxy::new(conn).await.ok()?;
    if let Ok(gnome_name) = BusName::try_from(gnome_bus_name) {
        if proxy.name_has_owner(gnome_name).await.unwrap_or(false) {
            return Some(WaylandBackendKind::Gnome);
        }
    }
    if let Ok(kde_name) = BusName::try_from(kde_bus_name) {
        if proxy.name_has_owner(kde_name).await.unwrap_or(false) {
            return Some(WaylandBackendKind::Kde);
        }
    }
    None
}
