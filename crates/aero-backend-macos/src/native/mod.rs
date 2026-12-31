//! Thin, audited `#[cfg(target_os = "macos")]` `objc2` / Carbon / `AXUIElement` / GCD adapter
//! (`TDD.md §7, §10.2`, `AGENTS.md §4–§5`).

pub mod app;
pub mod app_icon;
pub mod audio;
pub mod ax;
pub mod carbon;
pub mod driver;
pub mod ffi;
pub mod hud;
pub mod login_item;
mod onboarding;
pub(crate) mod pid_exit;
mod repeat;
pub mod secure_input;
pub mod spawn;
pub mod tray;
pub mod worker;

pub use app::{
    MacOsLiveHandle, MacOsRuntimeStart, MacOsShutdownHooks, enumerate_nsscreens,
    read_macos_version, recover_macos_windows_from_wal, run_macos_main_loop,
};
pub use app_icon::resolve_bundle_icon_rgba;
pub use ax::{
    AX_MESSAGING_TIMEOUT_SECS, cg_fallback_recovery_monitors, cg_query_pointer_position,
    cg_warp_pointer, cg_window_layer_snapshot, configure_system_wide_ax_timeout,
    is_accessibility_trusted, is_left_mouse_button_down, recover_macos_entries_parallel,
};
pub use driver::LiveMacOsDriver;
pub use ffi::{process_start_time_us, spawn_macos_watchdog_child};
pub use onboarding::{
    MacOsStartupAlertKind, confirm_macos_recovery_archive, is_bundled_macos_app,
    request_startup_access, show_macos_startup_alert,
};

/// Queries whether macOS Secure Event Input is currently active (`TDD.md §7.3.4`).
#[must_use]
pub fn is_secure_input_enabled() -> bool {
    carbon::CarbonHotkeyManager::is_secure_input_enabled()
}
