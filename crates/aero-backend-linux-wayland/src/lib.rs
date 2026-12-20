#![forbid(unsafe_code)]

//! Linux Wayland compositor bridge backend (`GNOME 46-51` & `KDE Plasma 6`) (`TDD.md §8.3`).

pub mod install_bridge;
pub mod keymap;
pub mod protocol;
pub mod reconciler;

#[cfg(target_os = "linux")]
pub mod detect;
#[cfg(target_os = "linux")]
mod gesture;
#[cfg(target_os = "linux")]
pub mod gnome;
#[cfg(target_os = "linux")]
pub mod kde;
#[cfg(target_os = "linux")]
pub mod kglobalaccel;
#[cfg(target_os = "linux")]
pub mod lock_watcher;
#[cfg(target_os = "linux")]
pub mod sni_tray;

#[cfg(target_os = "linux")]
fn unix_bus_path(address: &zbus::Address) -> Option<std::path::PathBuf> {
    use zbus::address::{Transport, transport::UnixSocket};
    let Transport::Unix(unix) = address.transport() else {
        return None;
    };
    match unix.path() {
        UnixSocket::File(path) => Some(path.clone()),
        UnixSocket::Abstract(name) => {
            let mut path = std::ffi::OsString::from("\0");
            path.push(name);
            Some(path.into())
        }
        _ => None,
    }
}

use aero_platform::BackendCapabilities;
use thiserror::Error;

/// Active Linux Wayland compositor target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WaylandBackendKind {
    Gnome,
    Kde,
}

/// Errors returned during Linux Wayland backend initialization, bridge transport, or recovery.
#[derive(Debug, Error)]
pub enum WaylandError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("D-Bus error: {0}")]
    Dbus(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("bridge installation error: {0}")]
    Install(String),
}

/// Capabilities advertised by the GNOME Shell 46-51 Wayland bridge (`TDD.md §6.1, §8.3`).
///
/// Omits `FOCUS_FOLLOWS_MOUSE` to match `TDD.md §6.1` & `aero-config` and avoid 20 Hz idle
/// pointer polling (preserving `< 0.1%` idle CPU budget, `R1-M1`, `R2-M4`).
#[must_use]
pub const fn gnome_capabilities() -> BackendCapabilities {
    BackendCapabilities::MODAL_SINGLE_KEYS
        .union(BackendCapabilities::MODAL_SWALLOWS_UNBOUND)
        .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
        .union(BackendCapabilities::POINTER_WARP)
        .union(BackendCapabilities::POINTER_QUERY)
        .union(BackendCapabilities::ASYNC_CONFIGURE)
        .union(BackendCapabilities::NATIVE_FULLSCREEN)
        .union(BackendCapabilities::NATIVE_MINIMIZE)
        .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
        .union(BackendCapabilities::VOLUME_CONTROL)
        .union(BackendCapabilities::LOGIN_ITEM)
        .union(BackendCapabilities::TRAY_ICON)
}

/// Capabilities advertised by the KDE Plasma 6 `KWin` bridge (`TDD.md §6.1, §8.3`).
///
/// Omits `MODAL_SINGLE_KEYS`, `POINTER_WARP`, and `POINTER_QUERY` by default; dynamically unlocks
/// `MODAL_SINGLE_KEYS` when `[os.linux.kde] modal-overlay = true`.
#[must_use]
pub const fn kde_capabilities(modal_overlay: bool) -> BackendCapabilities {
    let base = BackendCapabilities::DYNAMIC_HOTKEY_RELOAD
        .union(BackendCapabilities::KWIN_SHOW_RECEIPTS)
        .union(BackendCapabilities::ASYNC_CONFIGURE)
        .union(BackendCapabilities::NATIVE_FULLSCREEN)
        .union(BackendCapabilities::NATIVE_MINIMIZE)
        .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
        .union(BackendCapabilities::VOLUME_CONTROL)
        .union(BackendCapabilities::LOGIN_ITEM)
        .union(BackendCapabilities::TRAY_ICON);
    if modal_overlay {
        base.union(BackendCapabilities::MODAL_SINGLE_KEYS)
    } else {
        base
    }
}
