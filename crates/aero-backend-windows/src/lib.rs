//! Native Windows backend (`v0.6.0`, `TDD.md §9`).
//!
//! Pure submodules (`keymap`, `geometry`, `shell`) compile and run unit tests on every OS.
//! Win32 FFI modules (`hook`, `backend`) are gated behind `#[cfg(windows)]`.

pub mod geometry;
pub mod keymap;
pub mod login_item;
pub mod shell;
pub mod shell_com;
pub mod tray;
pub mod volume;

#[cfg(windows)]
pub mod backend;
#[cfg(windows)]
pub mod hook;
#[cfg(windows)]
pub mod proc_spawn;
#[cfg(windows)]
pub mod win32_util;

#[cfg(windows)]
pub use backend::{WindowsBackend, open_config_file};
pub use geometry::{
    CROSS_DPI_SETTLE_DEADLINE_US, CrossDpiMoveState, ShadowInsets, auto_hide_taskbar_inset_px,
    clamp_shadow_insets, compute_shadow_insets,
};
pub use keymap::{
    AERO_INPUT_TAG_ENV, ALTGR_LEAD_IN_SCAN, DEFAULT_MASK_KEY_VK, HookDecision, KeyEventInput,
    ModeKeymap, NormalizedScanCode, WindowsKeyState, compile_mode_keymap, generate_input_tag,
    normalize_scancode, physical_key_to_scancode,
};
pub use shell::{
    CloakBuildStatus, ComShellClientsState, HideStrategy, WindowsBuildVersion,
    check_cloak_build_support, select_hide_strategy,
};
pub use shell_com::query_windows_build_version;
