#![forbid(unsafe_code)]

//! macOS Accessibility / Carbon / `AppKit` backend engine (`TDD.md §7, §10.2`).
//!
//! Slice 2A implements the complete pure-Rust macOS engine (`corner`, `keymap`, `mailbox`, `eui`,
//! `layer_cache`, `tabs`, `recovery`, and [`MacOsEngine`] implementing `PlatformBackend`) behind
//! the thin [`MacOsSystemDriver`] boundary so 100% of macOS state machines and algorithms compile
//! and execute deterministic L2/L4 tests across macOS, Linux, and Windows.

pub mod corner;
pub mod engine;
pub mod eui;
pub mod keymap;
pub mod layer_cache;
pub mod mailbox;
pub mod recovery;
pub mod tabs;

pub use corner::{
    AppKitRect, OptimalHideCorner, OptimalHideCornerResult, RawMacOsDisplay, ZOOM_BUNDLE_ID,
    appkit_rect_to_top_left, compute_optimal_hide_corner, compute_park_position,
    normalize_macos_monitors, plan_macos_corner_park_position,
};
pub use engine::{
    DiscoveredMacOsWindow, MacOsEngine, MacOsEngineConfig, MacOsEventSink, MacOsSystemDriver,
};
pub use eui::{
    AxCallResult, AxErrorCode, AxErrorDisposition, AxFrameOps, AxGeometryExecOutcome,
    EUI_IDLE_RESTORE_US, EuiSessionState, EuiState, HUNG_APP_THRESHOLD_US, classify_ax_error,
};
pub use keymap::{
    CARBON_CMD_KEY, CARBON_CONTROL_KEY, CARBON_OPTION_KEY, CARBON_SHIFT_KEY, CarbonHotkeySpec,
    OSSTATUS_EVENT_HOTKEY_EXISTS_ERR, OSSTATUS_EVENT_HOTKEY_INVALID_ERR,
    OSSTATUS_EVENT_INTERNAL_ERR, OSSTATUS_PARAM_ERR, compile_carbon_keymap,
    format_register_hotkey_error, modifiers_to_carbon_mask, physical_key_to_macos_vk,
};
pub use layer_cache::{LAYER_CACHE_TTL_US, WindowLayerCache};
pub use mailbox::{DrainedWorkerBatch, MAX_CONTROL_OPS, WorkerControlOp, WorkerMailbox};
pub use recovery::{
    FALLBACK_MENUBAR_NOTCH_INSET, MIN_VISIBLE_EDGE_PT, MacOsRecoveryDecision, MacOsRecoveryMonitor,
    PARKED_CORNER_PROXIMITY_PT, clamp_restore_rect_to_monitors, decide_macos_recovery_action,
    is_comfortably_visible_on_monitors,
};
pub use tabs::{NativeTabRemapOutcome, NativeTabTracker, ObservedTabWindow};
