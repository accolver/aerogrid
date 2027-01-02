#![forbid(unsafe_code)]

//! `aero-daemon` library crate: 2-lane Brain actor, Dual Echo-Suppression FSMs,
//! off-Brain `PlanCoordinator`, 2-phase atomic WAL, and config watcher (`TDD.md §6, §10`).

pub mod agent;
pub mod app_rules;
pub mod brain;
pub mod config_discovery;
pub mod config_file;
pub mod coordinator;
pub mod desktop;
pub mod echo;
pub mod exec;
mod loaded;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use loaded::{LoadedProbe, configure_loaded_probe};
pub mod wal;
pub mod watcher;
pub mod win_log;

pub use brain::runtime::{DaemonHandle, FifoPlatformEventSink, HeadlessMockBackend};
pub use brain::{
    BrainConfig, CompletedIpcReply, DaemonBrain, DispatchedPlanPacket, PendingCoordinatorOp,
    PendingReloadRequest, PendingWalRemap,
};
pub use config_discovery::{
    ConfigDiscovery, LoadedConfigSource, discover_config_file, discover_config_file_from_env,
    discover_config_file_windows, load_config_source_blocking, should_merge_defaults_for_disk_path,
};
pub use coordinator::{PlanCoordinator, PlanCoordinatorConfig};
pub use echo::{
    FocusEchoFsm, GeometryEchoFsm, GeometryState, SetFrameRequest, geometry_tolerance_px,
};
pub use exec::{ExecDispatcher, MAX_PENDING_EXEC_JOBS, PendingExecJob};
pub use wal::{
    DiskWalWriter, FaultWalWriter, WAL_SCHEMA_VERSION, WalDocument, WalError, WalMonitorEntry,
    WalPayload, WalWriter, current_os_boot_id, is_linux_pid_alive, read_and_verify_wal,
    remove_wal_if_present, resolve_default_wal_path,
};
pub use watcher::{
    CONFIG_WATCH_DEBOUNCE, ConfigWatcherHandle, spawn_config_watcher, spawn_config_watcher_on,
};
