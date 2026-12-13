//! 2-Lane Brain Actor & Serialized `ShellTransaction` Engine (`TDD.md §6.2–§6.4`).
//!
//! - **Lane 1 (Immediate OS Causal Queue):** Reduces lifecycle, focus, lock/unlock, monitor
//!   hotplug, `ApplyOutcome`, and `RpcResult` immediately in `< 0.5 ms` with zero blocking I/O.
//! - **Lane 2 (Serialized `ShellTransaction` Command Lane):** Executes strictly ONE active
//!   `ShellTransaction` at a time (FIFO). When an AST command suspends on an off-Brain RPC
//!   (`CommandToken`), accumulated layout plans flush first, `tx_focus_guard` absorbs unsolicited
//!   OS focus noise (never blocking explicit user clicks or `WindowDestroyed`), continuation
//!   targets stay anchored by stable `WindowId`, and a bounded `1.5 s` `SimInstant` deadline
//!   prevents hangs.
//! - **Coalesced Background Queue:** Collapses latest geometry observations, title updates, and
//!   full-refresh triggers when Lanes 1 & 2 are idle.

pub mod commands;
pub mod format_eval;
pub mod runtime;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aero_classify::WindowDecision;
use aero_cli_args::{
    CmdArgs, ExitCode, LogicalWorkspaceName, ParsedCmd, ServerEventType, Shell, parse_cmd_args,
};
use aero_config::{SynthesizedConfig, TargetProfile};
use aero_core::{
    Manageability, MruPolicy, NewWindowSpec, RestorePlacement, TitleHydrationState,
    UnmanageableReason, WindowId, WindowKey, WindowPlacement, WorkspaceKey, WorldState,
};
use aero_ipc::subscribe::SubscriberHub;
use aero_ipc::{ClientRequest, ServerAnswer, ServerEvent};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, DesiredLayoutPlan, FocusOp, HideMethod,
    MonitorInfo, NativeWindowStateOp, PlatformBackend, PlatformError, PlatformEvent,
    PlatformWindowHandle, Point, RecoveryEntry, Rect, RestoreSummary, RpcPayload,
    RuntimeBackendConfig, SimInstant, WindowCreationInfo, WindowHideOp, WindowShowMoveOp,
};
use smallvec::SmallVec;

use crate::config_discovery::LoadedConfigSource;
use crate::coordinator::PlanCoordinator;
use crate::echo::{
    FocusEchoFsm, GeometryEchoFsm, GeometryObservationAction, GeometryOutcomeAction,
    SetFrameRequest, geometry_tolerance_px,
};
use crate::exec::{MAX_PENDING_EXEC_JOBS, PendingExecJob};
use crate::wal::WalMonitorEntry;

use self::format_eval::{
    FormatContext, build_core_settings, callback_matches_window, callback_references_window_title,
    monitor_at_point,
};

/// Upper bound on executed commands per `ShellTransaction` (`TDD.md §5.1, §10.1`).
pub const MAX_TX_COMMANDS: usize = 1024;
/// Upper bound on nested callback / `trigger-binding` / `eval` recursion (`TDD.md §5.1, §10.1`).
pub const MAX_TX_RECURSION_DEPTH: usize = 16;
/// Bounded timeout for a suspended off-Brain async RPC (`1.5 s`, `TDD.md §6.2.2`).
pub const RPC_TIMEOUT_US: u64 = 1_500_000;
/// `PendingClose` / `PendingNativeFullscreen` timeout (`1.5 s`, `TDD.md §3.1`).
pub const PENDING_TRANSITION_TIMEOUT_US: u64 = 1_500_000;
/// Title-hydration one-shot window for `[[on-window-detected]]` (`500 ms`, `TDD.md §6.2.2`).
pub const TITLE_HYDRATION_WINDOW_US: u64 = 500_000;
/// Clean-shutdown synchronous restore budget (`1500 ms`, `TDD.md §10.2` Layer 3).
pub const CLEAN_SHUTDOWN_RESTORE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Per-PID hung-app backoff ladder (`1 s -> 2 s -> 5 s`, `TDD.md §6.4`).
pub const HUNG_APP_BACKOFF_US: [u64; 3] = [1_000_000, 2_000_000, 5_000_000];

/// Startup configuration for [`DaemonBrain`].
#[derive(Debug, Clone)]
pub struct BrainConfig {
    pub profile: TargetProfile,
    pub config: SynthesizedConfig,
    /// Explicit `--config-path` CLI flag if supplied (`None` enables upstream auto-discovery on reload).
    pub explicit_config_path: Option<PathBuf>,
    /// Currently active resolved configuration file path (`None` when running embedded default).
    pub config_path: Option<PathBuf>,
    /// BLAKE3 digest of the startup configuration text (if loaded from disk) for zero-race watcher setup.
    pub initial_config_hash: Option<[u8; 32]>,
    pub monitors: Vec<MonitorInfo>,
    pub read_only: bool,
    pub server_version_and_hash: String,
    /// When `true`, `emit_layout_plan` executes synchronously via `PlanCoordinator::execute_plan_sync`
    /// (deterministic L4 `SimClock` mode). When `false`, plans are pushed into `pending_async_plans`
    /// for the Tokio runtime to execute off-Brain via `PlanCoordinator::execute_plan_async`.
    pub sync_plan_execution: bool,
}

/// Off-Brain disk discovery and read request queued when `reload-config` suspends in async mode.
#[derive(Debug, Clone)]
pub struct PendingReloadRequest {
    pub token: CommandToken,
    pub explicit_path: Option<PathBuf>,
}

/// Completed IPC transaction reply paired with its caller-assigned request ID.
#[derive(Debug, Clone)]
pub struct CompletedIpcReply {
    pub request_id: u64,
    pub answer: ServerAnswer,
}

/// Outbound plan queued for async Tokio `PlanCoordinator::execute_plan_async`.
#[derive(Debug, Clone)]
pub struct DispatchedPlanPacket {
    pub plan: DesiredLayoutPlan,
    pub monitors: Vec<WalMonitorEntry>,
    pub now_ms: u64,
    /// Deferred native window-state RPCs (`macos-native-*`) that MUST dispatch strictly AFTER
    /// Stage A/B of this plan (e.g. chained `workspace 2; macos-native-fullscreen on`, `H1`).
    pub after_plan_native_states: Vec<(CommandToken, PlatformWindowHandle, NativeWindowStateOp)>,
}

/// Origin metadata for a Lane-2 `ShellTransaction`.
#[derive(Debug, Clone)]
pub enum TransactionOrigin {
    Ipc {
        request_id: u64,
        read_only: bool,
        stdin: String,
    },
    Hotkey {
        binding_id: u32,
        mode: String,
        binding_label: String,
    },
    WindowDetected {
        window_id: WindowId,
    },
    Internal,
}

/// Pending async RPC kind awaited by a suspended `ShellTransaction`.
#[derive(Debug, Clone)]
pub(super) enum PendingRpcKind {
    SetActiveMode {
        target_mode: String,
    },
    CloseWindow {
        window_key: WindowKey,
    },
    DebugWindow {
        handle: PlatformWindowHandle,
    },
    Volume,
    QueryPointerForMoveMouse {
        target: aero_cli_args::MouseTarget,
        fail_if_noop: bool,
    },
    FetchTitlesThenResume {
        cmd: CmdArgs,
        requested_handles: Vec<PlatformWindowHandle>,
    },
    ReloadConfig {
        dry_run: bool,
        warnings_as_errors: bool,
    },
    SetNativeWindowState {
        window_key: WindowKey,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
        fail_if_noop: bool,
    },
}

/// Active suspended RPC state held on the single active Lane-2 transaction.
#[derive(Debug, Clone)]
pub(super) struct SuspendedRpc {
    pub token: CommandToken,
    pub kind: PendingRpcKind,
    pub deadline: SimInstant,
    pub pid_hint: Option<u32>,
}

/// Explicit continuation-stack frame for non-blocking resumable `Shell<CmdArgs>` execution.
#[derive(Debug, Clone)]
pub(super) enum ShellFrame {
    ExecShell {
        shell: Shell<CmdArgs>,
        depth: usize,
    },
    SeqRest {
        remaining: VecDeque<Shell<CmdArgs>>,
        depth: usize,
    },
    AndRest {
        remaining: VecDeque<Shell<CmdArgs>>,
        depth: usize,
    },
    OrRest {
        remaining: VecDeque<Shell<CmdArgs>>,
        depth: usize,
    },
    PipeRest {
        remaining: VecDeque<Shell<CmdArgs>>,
        rightmost_nonzero: i32,
        saved_pipe_input: String,
        depth: usize,
    },
    RestoreAnchor {
        prev_window: Option<WindowId>,
        prev_workspace: Option<LogicalWorkspaceName>,
    },
    RestoreHookResult {
        saved_exit_code: i32,
        saved_last_stdout: String,
        saved_pipe_input: String,
    },
}

/// Outcome of executing one leaf `CmdArgs` inside an active `ShellTransaction`.
#[derive(Debug, Clone)]
pub(super) enum CmdStepOutcome {
    Finished {
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
    PushShell {
        shell: Shell<CmdArgs>,
        anchor_window: Option<WindowId>,
        anchor_workspace: Option<LogicalWorkspaceName>,
        increment_depth: bool,
    },
    Suspend {
        token: CommandToken,
        kind: PendingRpcKind,
        pid_hint: Option<u32>,
    },
}

#[derive(Debug, Clone)]
pub(super) struct QueuedTransaction {
    pub origin: TransactionOrigin,
    pub shell: Shell<CmdArgs>,
    pub anchor_window: Option<WindowId>,
    pub anchor_workspace: Option<LogicalWorkspaceName>,
}

#[derive(Debug, Clone)]
pub(super) struct ActiveTransaction {
    pub origin: TransactionOrigin,
    pub frames: Vec<ShellFrame>,
    pub suspended: Option<SuspendedRpc>,
    pub anchor_window: Option<WindowId>,
    pub anchor_workspace: Option<LogicalWorkspaceName>,
    pub pipe_input: String,
    /// When `> 0`, stdout from leaf commands (including sub-shells like `eval`) is buffered into
    /// `pipe_stage_stdout` instead of leaking directly into `stdout_acc`.
    pub pipe_capture_depth: usize,
    pub pipe_stage_stdout: String,
    pub last_exit_code: i32,
    pub last_stdout: String,
    pub stdout_acc: String,
    pub stderr_acc: String,
    pub cmds_executed: usize,
    pub current_depth: usize,
}

impl ActiveTransaction {
    fn new(queued: QueuedTransaction) -> Self {
        let initial_stdin = match &queued.origin {
            TransactionOrigin::Ipc { stdin, .. } => stdin.clone(),
            _ => String::new(),
        };
        Self {
            origin: queued.origin,
            frames: vec![ShellFrame::ExecShell {
                shell: queued.shell,
                depth: 0,
            }],
            suspended: None,
            anchor_window: queued.anchor_window,
            anchor_workspace: queued.anchor_workspace,
            pipe_input: initial_stdin,
            pipe_capture_depth: 0,
            pipe_stage_stdout: String::new(),
            last_exit_code: 0,
            last_stdout: String::new(),
            stdout_acc: String::new(),
            stderr_acc: String::new(),
            cmds_executed: 0,
            current_depth: 0,
        }
    }

    pub(super) const fn is_read_only(&self) -> bool {
        matches!(
            self.origin,
            TransactionOrigin::Ipc {
                read_only: true,
                ..
            }
        )
    }
}

/// Core 2-Lane Brain Actor (`TDD.md §6.2–§6.4`).
#[allow(clippy::struct_excessive_bools)]
pub struct DaemonBrain {
    pub(super) world: WorldState,
    pub(super) profile: TargetProfile,
    pub(super) config: SynthesizedConfig,
    pub(super) explicit_config_path: Option<PathBuf>,
    pub(super) config_path: Option<PathBuf>,
    pub(super) config_generation: u64,
    pub(super) last_loaded_config_hash: Option<[u8; 32]>,
    pub(super) read_only_daemon: bool,
    pub(super) server_version_and_hash: String,
    pub(super) backend: Arc<dyn PlatformBackend>,
    pub(super) coordinator: Arc<PlanCoordinator>,
    pub(super) hub: Arc<SubscriberHub>,
    pub(super) focus_fsm: FocusEchoFsm,
    pub(super) geometry_fsm: GeometryEchoFsm,

    pub(super) active_mode: Option<String>,
    pub(super) enabled: bool,
    pub(super) during_startup: bool,
    pub(super) shutdown_requested: bool,
    /// When `true` (e.g. macOS `C4`), external clean-shutdown orchestration runs the single
    /// authoritative restore pass after `PlanCoordinator` quiesces and OS workers stop (`H9`).
    pub(super) defer_shutdown_restore: bool,
    pub(super) last_restore_summary: Option<RestoreSummary>,

    pub(super) tx_gen: u64,
    pub(super) focus_gen: u64,
    pub(super) plan_id: u64,
    pub(super) wal_seq: u64,
    pub(super) topology_epoch: u64,
    pub(super) next_cmd_token: u64,

    pub(super) hidden_handles: BTreeSet<PlatformWindowHandle>,
    pub(super) last_dispatched_rects: BTreeMap<PlatformWindowHandle, Rect>,
    pub(super) last_dispatched_floating: BTreeMap<PlatformWindowHandle, bool>,
    pub(super) last_dispatched_focus: Option<PlatformWindowHandle>,
    pub(super) last_observed_native_focus: Option<PlatformWindowHandle>,
    pub(super) prev_focused_window: Option<WindowKey>,
    pub(super) last_known_focused_window: Option<WindowKey>,
    pub(super) last_pointer_pos: Option<Point>,
    pub(super) pending_warp_pointer: Option<Point>,
    pub(super) next_window_layout_override: Option<aero_cli_args::LayoutDescription>,

    /// Handles marked `Unmanageable` (e.g. Win32 UIPI `AccessDenied`), surfaced in `debug-windows`.
    pub(super) unmanageable_handles: BTreeMap<PlatformWindowHandle, UnmanageableReason>,
    /// Per-PID exponential backoff (`1s -> 2s -> 5s`) on hung-app RPC timeouts (never GCs windows!).
    pub(super) hung_app_backoff: BTreeMap<u32, (u32, SimInstant)>,
    /// Active WAL failure warning raised when Stage B hides were aborted fail-safe.
    pub(super) wal_warning_active: Option<String>,
    /// Windows hidden by a specific plan so `ApplyOutcome::WalFailed` rolls back `hidden_handles`.
    pub(super) plan_hidden_handles: BTreeMap<u64, Vec<PlatformWindowHandle>>,
    /// Latest `plan_id` that touched each handle (gates `WalFailed` rollback against supersession).
    pub(super) handle_last_plan_id: BTreeMap<PlatformWindowHandle, u64>,
    /// Fired `[[on-window-detected]]` callback indices per window (for 500ms title-hydration gate).
    pub(super) fired_window_callbacks: BTreeMap<WindowId, BTreeSet<usize>>,
    /// Snapshot of handles observed when `SessionLocked` froze the world.
    pub(super) lock_frozen_handles: BTreeSet<PlatformWindowHandle>,
    /// 1.5s settle deadline after `SessionUnlocked` before pruning `Dead` tombstones (`TDD.md §6.4`).
    pub(super) unlock_prune_deadline: Option<SimInstant>,

    /// Last published subscribe state to avoid duplicate events.
    pub(super) last_pub_workspace: LogicalWorkspaceName,
    pub(super) last_pub_focus_window: Option<WindowId>,
    pub(super) last_pub_monitor_id: String,

    // 2-Lane queues + coalesced background queue (`TDD.md §6.2.1`):
    pub(super) lane1_os_queue: VecDeque<PlatformEvent>,
    pub(super) lane2_tx_queue: VecDeque<QueuedTransaction>,
    pub(super) active_tx: Option<ActiveTransaction>,
    pub(super) bg_geometry: BTreeMap<PlatformWindowHandle, (Rect, bool, SimInstant)>,
    pub(super) bg_titles: BTreeMap<PlatformWindowHandle, (String, SimInstant)>,
    pub(super) bg_full_refresh_epoch: Option<u64>,

    pub(super) completed_ipc: VecDeque<CompletedIpcReply>,
    pub(super) pending_async_plans: VecDeque<DispatchedPlanPacket>,
    pub(super) pending_async_native_states:
        VecDeque<(CommandToken, PlatformWindowHandle, NativeWindowStateOp)>,
    pub(super) pending_async_reloads: VecDeque<PendingReloadRequest>,
    pub(super) pending_exec_jobs: VecDeque<PendingExecJob>,
    pub(super) after_startup_dispatched: bool,
    pub(super) sync_plan_execution: bool,
    pub(super) now: SimInstant,
}

impl std::fmt::Debug for DaemonBrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonBrain")
            .field("profile", &self.profile)
            .field("active_mode", &self.active_mode)
            .field("enabled", &self.enabled)
            .field("tx_gen", &self.tx_gen)
            .field("plan_id", &self.plan_id)
            .field("wal_seq", &self.wal_seq)
            .finish_non_exhaustive()
    }
}

impl DaemonBrain {
    #[must_use]
    pub fn new(
        cfg: BrainConfig,
        backend: Arc<dyn PlatformBackend>,
        coordinator: Arc<PlanCoordinator>,
        hub: Arc<SubscriberHub>,
        now: SimInstant,
    ) -> Self {
        let core_settings = build_core_settings(&cfg.config, &cfg.monitors);
        let world = WorldState::new(cfg.monitors, core_settings);
        let initial_ws = world.workspaces()[world.global_focus().workspace]
            .name
            .clone();
        let initial_mon = world.monitors()
            [world.workspaces()[world.global_focus().workspace].monitor()]
        .info
        .id
        .clone();
        let initial_mode = if cfg.config.modes.contains_key("main") {
            Some("main".to_owned())
        } else {
            cfg.config.modes.keys().next().cloned()
        };

        let brain = Self {
            world,
            profile: cfg.profile,
            config: cfg.config,
            explicit_config_path: cfg.explicit_config_path,
            config_path: cfg.config_path,
            config_generation: 1,
            last_loaded_config_hash: cfg.initial_config_hash,
            read_only_daemon: cfg.read_only,
            server_version_and_hash: cfg.server_version_and_hash,
            backend,
            coordinator,
            hub,
            focus_fsm: FocusEchoFsm::new(),
            geometry_fsm: GeometryEchoFsm::new(),
            active_mode: initial_mode,
            enabled: true,
            during_startup: false,
            shutdown_requested: false,
            defer_shutdown_restore: false,
            last_restore_summary: None,
            tx_gen: 0,
            focus_gen: 0,
            plan_id: 0,
            wal_seq: 0,
            topology_epoch: 1,
            next_cmd_token: 1,
            hidden_handles: BTreeSet::new(),
            last_dispatched_rects: BTreeMap::new(),
            last_dispatched_floating: BTreeMap::new(),
            last_dispatched_focus: None,
            last_observed_native_focus: None,
            prev_focused_window: None,
            last_known_focused_window: None,
            last_pointer_pos: None,
            pending_warp_pointer: None,
            next_window_layout_override: None,
            unmanageable_handles: BTreeMap::new(),
            hung_app_backoff: BTreeMap::new(),
            wal_warning_active: None,
            plan_hidden_handles: BTreeMap::new(),
            handle_last_plan_id: BTreeMap::new(),
            fired_window_callbacks: BTreeMap::new(),
            lock_frozen_handles: BTreeSet::new(),
            unlock_prune_deadline: None,
            last_pub_workspace: initial_ws,
            last_pub_focus_window: None,
            last_pub_monitor_id: initial_mon,
            lane1_os_queue: VecDeque::new(),
            lane2_tx_queue: VecDeque::new(),
            active_tx: None,
            bg_geometry: BTreeMap::new(),
            bg_titles: BTreeMap::new(),
            bg_full_refresh_epoch: None,
            completed_ipc: VecDeque::new(),
            pending_async_plans: VecDeque::new(),
            pending_async_native_states: VecDeque::new(),
            pending_async_reloads: VecDeque::new(),
            pending_exec_jobs: VecDeque::new(),
            after_startup_dispatched: false,
            sync_plan_execution: cfg.sync_plan_execution,
            now,
        };
        brain.sync_runtime_backend_config();
        brain
    }

    // --- Read-only inspection getters (used by tests & runtime) ---

    #[must_use]
    pub const fn world(&self) -> &WorldState {
        &self.world
    }

    #[must_use]
    pub fn active_mode(&self) -> Option<&str> {
        self.active_mode.as_deref()
    }

    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub const fn config_generation(&self) -> u64 {
        self.config_generation
    }

    #[must_use]
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    #[must_use]
    pub fn explicit_config_path(&self) -> Option<&Path> {
        self.explicit_config_path.as_deref()
    }

    #[must_use]
    pub const fn last_loaded_config_hash(&self) -> Option<[u8; 32]> {
        self.last_loaded_config_hash
    }

    #[must_use]
    pub const fn is_read_only_daemon(&self) -> bool {
        self.read_only_daemon
    }

    #[must_use]
    pub const fn auto_reload_config_enabled(&self) -> bool {
        self.config.auto_reload_config
    }

    /// Configures whether `handle_shutdown_requested` skips inline blocking window restoration
    /// because an external shutdown coordinator (macOS `C4`) owns single-pass restoration (`H9`).
    pub const fn set_defer_shutdown_restore(&mut self, defer: bool) {
        self.defer_shutdown_restore = defer;
    }

    #[must_use]
    pub const fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested
    }

    #[must_use]
    pub const fn last_restore_summary(&self) -> Option<RestoreSummary> {
        self.last_restore_summary
    }

    #[must_use]
    pub fn wal_warning(&self) -> Option<&str> {
        self.wal_warning_active.as_deref()
    }

    #[must_use]
    pub const fn has_active_transaction(&self) -> bool {
        self.active_tx.is_some()
    }

    /// True iff ANY Brain deadline timer is armed (RPC, Focus FSM, Geometry FSM, `PendingTransition`,
    /// or post-unlock tombstone settle grace) so `run_actor_loop` sweeps them reliably (`TDD.md §6.3`).
    #[must_use]
    pub fn has_pending_deadlines(&self) -> bool {
        self.active_tx.is_some()
            || self.focus_fsm.expectation().is_some()
            || self.geometry_fsm.has_active_deadlines()
            || self.world.has_pending_transitions()
            || self.unlock_prune_deadline.is_some()
    }

    #[must_use]
    pub fn is_window_hidden(&self, handle: PlatformWindowHandle) -> bool {
        self.hidden_handles.contains(&handle)
    }

    #[must_use]
    pub fn unmanageable_reason(&self, handle: PlatformWindowHandle) -> Option<UnmanageableReason> {
        self.unmanageable_handles.get(&handle).copied()
    }

    #[must_use]
    pub fn hung_app_backoff_until(&self, pid: u32) -> Option<(u32, SimInstant)> {
        self.hung_app_backoff.get(&pid).copied()
    }

    #[must_use]
    pub const fn geometry_fsm(&self) -> &GeometryEchoFsm {
        &self.geometry_fsm
    }

    #[must_use]
    pub const fn focus_fsm(&self) -> &FocusEchoFsm {
        &self.focus_fsm
    }

    #[must_use]
    pub fn capabilities(&self) -> BackendCapabilities {
        self.backend.capabilities()
    }

    pub fn take_completed_ipc(&mut self) -> Vec<CompletedIpcReply> {
        self.completed_ipc.drain(..).collect()
    }

    pub fn take_pending_async_plans(&mut self) -> Vec<DispatchedPlanPacket> {
        self.pending_async_plans.drain(..).collect()
    }

    pub fn take_pending_async_native_states(
        &mut self,
    ) -> Vec<(CommandToken, PlatformWindowHandle, NativeWindowStateOp)> {
        self.pending_async_native_states.drain(..).collect()
    }

    pub fn take_pending_async_reloads(&mut self) -> Vec<PendingReloadRequest> {
        self.pending_async_reloads.drain(..).collect()
    }

    pub fn take_pending_exec_jobs(&mut self) -> Vec<PendingExecJob> {
        self.pending_exec_jobs.drain(..).collect()
    }

    /// Synchronizes effective dynamic runtime config toggles (`C4`) to the platform backend.
    pub(super) fn sync_runtime_backend_config(&self) {
        self.backend
            .on_runtime_config_changed(RuntimeBackendConfig {
                automatically_unhide_macos_hidden_apps: self.enabled
                    && !self.read_only_daemon
                    && self.config.automatically_unhide_macos_hidden_apps,
            });
    }

    /// Enqueues `after-startup-command` at most once strictly after IPC bind/serve, initial keymap
    /// installation, and initial window adoption kick-off (`H1`).
    pub fn enqueue_after_startup_command(&mut self) -> bool {
        if self.after_startup_dispatched
            || self.read_only_daemon
            || !self.enabled
            || self.shutdown_requested
            || matches!(self.config.after_startup_command, Shell::Empty)
        {
            return false;
        }
        self.after_startup_dispatched = true;
        self.lane2_tx_queue.push_back(QueuedTransaction {
            origin: TransactionOrigin::Internal,
            shell: self.config.after_startup_command.clone(),
            anchor_window: None,
            anchor_workspace: None,
        });
        true
    }

    pub(super) fn enqueue_exec_job(&mut self, job: PendingExecJob) {
        if self.shutdown_requested || self.read_only_daemon {
            return;
        }
        if self.pending_exec_jobs.len() >= MAX_PENDING_EXEC_JOBS {
            eprintln!(
                "WARN: Brain pending exec queue full ({MAX_PENDING_EXEC_JOBS}); dropping exec job"
            );
            return;
        }
        self.pending_exec_jobs.push_back(job);
    }

    /// Computes initial `subscribe` snapshot events (`TDD.md §5.2`):
    /// - `focused-workspace-changed` has `prevWorkspace == workspace`
    /// - Skips `window-detected` and `binding-triggered`
    /// - Runs even while `enable off`!
    #[must_use]
    pub fn initial_subscribe_events(&self, events: &[ServerEventType]) -> Vec<ServerEvent> {
        let mut out = Vec::new();
        let gf = self.world.global_focus();
        let ws_name = self.world.workspaces()[gf.workspace]
            .name
            .as_str()
            .to_owned();
        let focused_wid = gf.window.map(|wk| self.world.windows()[wk].id.0);
        let mk = self.world.workspaces()[gf.workspace].monitor();
        let mon = &self.world.monitors()[mk].info;

        for &ev in events {
            match ev {
                ServerEventType::FocusChanged => out.push(ServerEvent::FocusChanged {
                    window_id: focused_wid,
                    workspace: ws_name.clone(),
                }),
                ServerEventType::FocusedMonitorChanged => {
                    out.push(ServerEvent::FocusedMonitorChanged {
                        monitor_id: mon.id.clone(),
                        monitor_name: mon.name.clone(),
                    });
                }
                ServerEventType::FocusedWorkspaceChanged => {
                    out.push(ServerEvent::FocusedWorkspaceChanged {
                        workspace: ws_name.clone(),
                        prev_workspace: ws_name.clone(),
                    });
                }
                ServerEventType::ModeChanged => out.push(ServerEvent::ModeChanged {
                    mode: self.active_mode.clone(),
                }),
                ServerEventType::WindowDetected | ServerEventType::BindingTriggered => {}
            }
        }
        out
    }

    /// Pushes an incoming [`PlatformEvent`] into its proper scheduling lane (`TDD.md §6.2.1`).
    pub fn push_platform_event(&mut self, event: PlatformEvent) {
        match event {
            PlatformEvent::WindowGeometryObserved {
                handle,
                rect,
                left_mouse_down,
                at,
            } => {
                self.bg_geometry.insert(handle, (rect, left_mouse_down, at));
            }
            PlatformEvent::WindowTitleChanged { handle, title, at } => {
                self.bg_titles.insert(handle, (title, at));
            }
            PlatformEvent::FullRefreshRequested { epoch } => {
                self.bg_full_refresh_epoch = Some(
                    self.bg_full_refresh_epoch
                        .map_or(epoch, |prev| prev.max(epoch)),
                );
            }
            PlatformEvent::HotkeyTriggered { binding_id, at } => {
                self.advance_now(at);
                self.enqueue_hotkey_binding(binding_id);
            }
            other => self.lane1_os_queue.push_back(other),
        }
    }

    /// Submits an IPC `ClientRequest` onto Lane 2 (or answers fast read-only / parse errors immediately).
    pub fn submit_ipc_request(
        &mut self,
        request_id: u64,
        request: ClientRequest,
        connection_read_only: bool,
        now: SimInstant,
    ) {
        self.advance_now(now);
        self.auto_unlock_on_live_activity();

        let effective_ro = self.read_only_daemon || connection_read_only;
        let cmd = match parse_cmd_args(&request.args) {
            ParsedCmd::Help(help) => {
                self.push_ipc_reply(
                    request_id,
                    ServerAnswer::ok(help, &self.server_version_and_hash),
                );
                return;
            }
            ParsedCmd::Failure { msg, .. } => {
                self.push_ipc_reply(
                    request_id,
                    ServerAnswer::fail(msg, &self.server_version_and_hash),
                );
                return;
            }
            ParsedCmd::Cmd(cmd) => cmd,
        };

        if effective_ro && !cmd.kind().is_allowed_in_read_only() {
            self.push_ipc_reply(
                request_id,
                ServerAnswer::fail(
                    format!(
                        "Command '{}' is forbidden in --read-only mode",
                        cmd.kind().as_str()
                    ),
                    &self.server_version_and_hash,
                ),
            );
            return;
        }
        if !self.enabled && !cmd.kind().is_allowed_when_disabled() {
            self.push_ipc_reply(
                request_id,
                ServerAnswer::fail(
                    "AeroSpace is disabled (run 'aerospace enable on' to re-enable)",
                    &self.server_version_and_hash,
                ),
            );
            return;
        }

        let anchor_window = request.window_id.into_option().map(WindowId);
        let anchor_workspace = match request.workspace.into_option() {
            Some(raw) => match LogicalWorkspaceName::parse(&raw) {
                Ok(ws) => Some(ws),
                Err(err) => {
                    self.push_ipc_reply(
                        request_id,
                        ServerAnswer::fail(
                            format!("Invalid workspace '{raw}': {err}"),
                            &self.server_version_and_hash,
                        ),
                    );
                    return;
                }
            },
            None => None,
        };

        // Pure cached read-only list/config queries bypass Lane-2 serialization without blocking
        // behind a suspended transaction (`TDD.md §6.2.1`).
        if self.active_tx.is_some() && is_pure_cached_read_cmd(&cmd) {
            let answer = self.run_pure_read_bypass(&cmd, effective_ro);
            self.push_ipc_reply(request_id, answer);
            return;
        }

        self.lane2_tx_queue.push_back(QueuedTransaction {
            origin: TransactionOrigin::Ipc {
                request_id,
                read_only: effective_ro,
                stdin: request.stdin,
            },
            shell: Shell::Cmd(cmd),
            anchor_window,
            anchor_workspace,
        });
    }

    /// Drains Lane 1, Lane 2 (as far as non-suspended work allows), and Coalesced Background Queue,
    /// then sweeps deadlines against `now`.
    pub fn drain_all(&mut self, now: SimInstant) {
        self.advance_now(now);
        loop {
            while let Some(ev) = self.lane1_os_queue.pop_front() {
                self.reduce_lane1_event(ev);
            }
            self.drive_lane2();
            if !self.lane1_os_queue.is_empty() {
                continue;
            }
            if self.active_tx.is_none() && self.lane2_tx_queue.is_empty() {
                let drained_bg = self.drain_background();
                if drained_bg || !self.lane1_os_queue.is_empty() || !self.lane2_tx_queue.is_empty()
                {
                    continue;
                }
            }
            break;
        }
        self.expire_deadlines(self.now);
    }

    /// Sweeps RPC deadlines (`1.5 s`), `PendingTransition` expirations, and Echo FSM deadlines.
    pub fn expire_deadlines(&mut self, now: SimInstant) {
        self.advance_now(now);

        // 1. Suspended Lane-2 RPC deadline (`1.5 s`).
        let timed_out_rpc = self
            .active_tx
            .as_ref()
            .and_then(|tx| tx.suspended.as_ref())
            .filter(|rpc| self.now >= rpc.deadline)
            .map(|rpc| (rpc.token, rpc.pid_hint));
        if let Some((token, pid_hint)) = timed_out_rpc {
            if let Some(pid) = pid_hint {
                self.record_hung_app_timeout(pid);
            }
            self.resume_suspended_rpc(token, Err(PlatformError::Timeout));
            self.drive_lane2();
        }

        // 2. PendingClose / PendingNativeFullscreen / PendingNativeMinimize expirations + post-unlock 1.5s settle grace.
        if self.world.expire_pending_transitions(self.now) {
            self.emit_layout_plan();
            self.publish_state_diff_events();
        }
        if let Some(deadline) = self.unlock_prune_deadline {
            if self.now >= deadline {
                self.unlock_prune_deadline = None;
                let live: BTreeSet<PlatformWindowHandle> = self
                    .world
                    .windows()
                    .values()
                    .filter_map(aero_core::WindowNode::platform_handle)
                    .collect();
                self.world.unlock_and_prune_dead_tombstones(&live);
                self.lock_frozen_handles.clear();
                self.emit_layout_plan();
            }
        }

        // 3. Focus Echo FSM post-settle reconciliation check (compare against real native focus!).
        if self.focus_fsm.poll_reconcile_check(self.now) {
            if let Some(wk) = self.world.global_focus().window {
                if let Some(handle) = self.world.windows()[wk].platform_handle() {
                    if self.last_observed_native_focus != Some(handle) {
                        self.last_dispatched_focus = None;
                        self.emit_layout_plan();
                    }
                }
            }
        }

        // 4. Geometry Echo FSM deadline sweep (`Applying` retries & `Clamped` breaker).
        let geo_effects = self.geometry_fsm.expire_deadlines(self.now);
        for (handle, min_size) in geo_effects.newly_clamped {
            if let Some(wk) = self.world.window_by_handle(handle) {
                self.world
                    .set_window_manageability(wk, Manageability::Clamped { min_size });
            }
        }
        for handle in geo_effects.settled_to_idle {
            if let Some(wk) = self.world.window_by_handle(handle) {
                if matches!(
                    self.world.windows()[wk].manageability,
                    Manageability::Clamped { .. }
                ) {
                    self.world
                        .set_window_manageability(wk, Manageability::Managed);
                }
            }
        }
        if !geo_effects.retry_handles.is_empty() {
            for handle in geo_effects.retry_handles {
                let _ = self.last_dispatched_rects.remove(&handle);
            }
            self.emit_layout_plan();
        }
    }

    /// Completes a suspended Lane-2 `reload-config` transaction once off-Brain disk discovery and
    /// read finish (`TDD.md §6.2.2`).
    pub fn resume_config_reload(
        &mut self,
        token: CommandToken,
        result: Result<LoadedConfigSource, String>,
        now: SimInstant,
    ) {
        self.advance_now(now);
        let Some(mut tx) = self.active_tx.take() else {
            return;
        };
        let Some(rpc) = tx.suspended.take() else {
            self.active_tx = Some(tx);
            return;
        };
        if rpc.token != token {
            tx.suspended = Some(rpc);
            self.active_tx = Some(tx);
            return;
        }
        match rpc.kind {
            PendingRpcKind::ReloadConfig {
                dry_run,
                warnings_as_errors,
            } => match result {
                Ok(loaded) => {
                    match self.apply_reloaded_config_toml(loaded, dry_run, warnings_as_errors) {
                        CmdStepOutcome::Finished {
                            exit_code,
                            stdout,
                            stderr,
                        } => {
                            record_cmd_output(&mut tx, exit_code, &stdout, &stderr);
                        }
                        _ => record_cmd_output(&mut tx, 0, "", ""),
                    }
                }
                Err(err_msg) => {
                    // Upstream `parseConfig.swift:33-46` routes fatal discovery/read errors to stdout with exit 2.
                    record_cmd_output(&mut tx, ExitCode::Error.as_i32(), &err_msg, "");
                }
            },
            other => {
                tx.suspended = Some(SuspendedRpc {
                    token: rpc.token,
                    kind: other,
                    deadline: rpc.deadline,
                    pid_hint: rpc.pid_hint,
                });
                self.active_tx = Some(tx);
                return;
            }
        }
        self.active_tx = Some(tx);
        self.drain_all(self.now);
    }

    /// Applies an off-Brain `auto-reload-config` watcher reload when the daemon is enabled,
    /// writable, live, and idle between Lane-2 transactions (`TDD.md §4.1, §6.2.2`).
    pub(super) fn apply_background_config_reload(
        &mut self,
        loaded: LoadedConfigSource,
    ) -> ServerAnswer {
        if self.read_only_daemon {
            return ServerAnswer::fail(
                "Command 'reload-config' is forbidden in --read-only mode",
                &self.server_version_and_hash,
            );
        }
        if !self.enabled || self.shutdown_requested {
            return ServerAnswer::fail(
                "AeroSpace is disabled (run 'aerospace enable on' to re-enable)",
                &self.server_version_and_hash,
            );
        }
        match self.apply_reloaded_config_toml(loaded, false, false) {
            CmdStepOutcome::Finished {
                exit_code,
                stdout,
                stderr,
            } => {
                self.emit_layout_plan();
                self.publish_state_diff_events();
                ServerAnswer {
                    exit_code,
                    stdout,
                    stderr,
                    server_version_and_hash: self.server_version_and_hash.clone(),
                    data: None,
                }
            }
            _ => ServerAnswer::ok("", &self.server_version_and_hash),
        }
    }

    pub(super) fn advance_now(&mut self, at: SimInstant) {
        if at.0 > self.now.0 {
            self.now = at;
        }
    }

    pub(super) fn alloc_cmd_token(&mut self) -> CommandToken {
        let tok = CommandToken(self.next_cmd_token);
        self.next_cmd_token = self.next_cmd_token.saturating_add(1);
        tok
    }

    pub(super) fn push_ipc_reply(&mut self, request_id: u64, answer: ServerAnswer) {
        self.completed_ipc
            .push_back(CompletedIpcReply { request_id, answer });
    }

    fn auto_unlock_on_live_activity(&mut self) {
        if self.world.is_lock_frozen() || self.unlock_prune_deadline.is_some() {
            let live: BTreeSet<PlatformWindowHandle> = self
                .world
                .windows()
                .values()
                .filter_map(aero_core::WindowNode::platform_handle)
                .collect();
            self.world.unlock_and_prune_dead_tombstones(&live);
            self.lock_frozen_handles.clear();
            self.unlock_prune_deadline = None;
        }
    }

    fn enqueue_hotkey_binding(&mut self, binding_id: u32) {
        self.auto_unlock_on_live_activity();
        if !self.enabled || self.read_only_daemon {
            return;
        }
        let Some(mode_name) = self.active_mode.clone() else {
            return;
        };
        let Some(mode_cfg) = self.config.modes.get(&mode_name) else {
            return;
        };
        // `aero_config::export_platform_keymap` assigns 1-based binding IDs (`idx + 1`).
        let Some(zero_based_idx) = binding_id
            .checked_sub(1)
            .and_then(|v| usize::try_from(v).ok())
        else {
            return;
        };
        let Some((binding_label, shell)) = mode_cfg
            .bindings
            .iter()
            .nth(zero_based_idx)
            .map(|(k, v)| (k.clone(), v.commands.clone()))
        else {
            return;
        };
        self.hub.publish(&ServerEvent::BindingTriggered {
            mode: mode_name.clone(),
            binding: binding_label.clone(),
        });
        self.lane2_tx_queue.push_back(QueuedTransaction {
            origin: TransactionOrigin::Hotkey {
                binding_id,
                mode: mode_name,
                binding_label,
            },
            shell,
            anchor_window: None,
            anchor_workspace: None,
        });
    }

    fn reduce_lane1_event(&mut self, event: PlatformEvent) {
        match event {
            PlatformEvent::ShutdownRequested => self.handle_shutdown_requested(),
            PlatformEvent::SessionLocked { at } => self.handle_session_locked(at),
            PlatformEvent::SessionUnlocked { at } => self.handle_session_unlocked(at),
            PlatformEvent::MonitorTopologyChanged { epoch, monitors } => {
                self.handle_monitor_topology_changed(epoch, monitors);
            }
            PlatformEvent::WindowCreated { info, at } => {
                self.advance_now(at);
                self.handle_window_created(info, at);
            }
            PlatformEvent::WindowDestroyed { handle, at } => {
                self.advance_now(at);
                self.handle_window_destroyed(handle);
            }
            PlatformEvent::WindowHandleRemapped {
                old_handle,
                new_handle,
            } => self.handle_window_remapped(old_handle, new_handle),
            PlatformEvent::WindowFocused {
                handle,
                explicit_user_click,
                at,
            } => {
                self.advance_now(at);
                self.handle_window_focused(handle, explicit_user_click, at);
            }
            PlatformEvent::WindowStateChanged {
                handle,
                is_native_fullscreen,
                is_minimized,
                is_app_hidden,
                at,
            } => {
                self.advance_now(at);
                self.handle_window_state_changed(
                    handle,
                    is_native_fullscreen,
                    is_minimized,
                    is_app_hidden,
                );
            }
            PlatformEvent::PointerMoved { point, at } => {
                self.advance_now(at);
                self.handle_pointer_moved(point, at);
            }
            PlatformEvent::UserDragStarted { handle, at } => {
                self.advance_now(at);
                self.geometry_fsm.on_user_drag_started(handle);
                if let Some(wk) = self.world.window_by_handle(handle) {
                    self.world.set_window_user_manipulating(wk, true);
                }
            }
            PlatformEvent::UserDragEnded {
                handle,
                final_rect,
                at,
            } => {
                self.advance_now(at);
                if self.geometry_fsm.on_user_drag_ended(handle, final_rect) {
                    self.commit_user_drag(handle, final_rect);
                }
            }
            PlatformEvent::ApplyOutcome { outcome, at } => {
                self.advance_now(at);
                self.reduce_apply_outcome(outcome);
            }
            PlatformEvent::RpcResult { token, result, at } => {
                self.advance_now(at);
                self.resume_suspended_rpc(token, result);
            }
            PlatformEvent::WindowGeometryObserved { .. }
            | PlatformEvent::WindowTitleChanged { .. }
            | PlatformEvent::FullRefreshRequested { .. }
            | PlatformEvent::HotkeyTriggered { .. } => {}
        }
    }

    fn handle_session_locked(&mut self, at: SimInstant) {
        self.advance_now(at);
        self.lock_frozen_handles = self
            .world
            .windows()
            .values()
            .filter_map(aero_core::WindowNode::platform_handle)
            .collect();
        self.world.set_lock_frozen(true);
    }

    fn handle_session_unlocked(&mut self, at: SimInstant) {
        self.advance_now(at);
        // Request a full OS refresh first and hold `lock_frozen` for the 1.5s unlock settle grace
        // so reappearing windows restore before `Dead` tombstones are pruned (`TDD.md §6.4`).
        self.unlock_prune_deadline = Some(at.saturating_add_us(PENDING_TRANSITION_TIMEOUT_US));
        self.backend.request_full_refresh(self.topology_epoch);
        self.emit_layout_plan();
    }

    fn handle_monitor_topology_changed(&mut self, epoch: u64, monitors: Vec<MonitorInfo>) {
        self.topology_epoch = self.topology_epoch.max(epoch).saturating_add(1);
        let prev_scales: Vec<(String, u64)> = self
            .world
            .monitors()
            .values()
            .map(|m| (m.info.id.clone(), m.info.scale_factor.to_bits()))
            .collect();
        let new_scales: Vec<(String, u64)> = monitors
            .iter()
            .map(|m| (m.id.clone(), m.scale_factor.to_bits()))
            .collect();
        self.world.settings = build_core_settings(&self.config, &monitors);
        self.world.sync_monitors(monitors);
        if prev_scales != new_scales {
            let cleared = self.geometry_fsm.clear_all_clamped();
            for h in cleared {
                if let Some(wk) = self.world.window_by_handle(h) {
                    self.world
                        .set_window_manageability(wk, Manageability::Managed);
                }
            }
            self.last_dispatched_rects.clear();
        }
        self.emit_layout_plan();
        self.publish_state_diff_events();
    }

    fn handle_shutdown_requested(&mut self) {
        self.shutdown_requested = true;
        self.pending_exec_jobs.clear();
        self.cancel_active_transaction("daemon shutting down");
        if self.defer_shutdown_restore {
            return;
        }
        let summary = self
            .coordinator
            .restore_all_windows_blocking(CLEAN_SHUTDOWN_RESTORE_TIMEOUT);
        self.last_restore_summary = Some(summary);
    }

    fn handle_window_created(&mut self, info: WindowCreationInfo, at: SimInstant) {
        let handle = info.handle;
        if self.unmanageable_handles.contains_key(&handle) {
            return;
        }
        // Check lock-screen / proactive `closed_windows_cache` restoration first!
        if self.world.try_restore_from_closed_windows_cache(handle) {
            self.emit_layout_plan();
            self.publish_state_diff_events();
            return;
        }
        if self.world.window_by_handle(handle).is_some() {
            return;
        }

        let target_ws = self.world.global_focus().workspace;
        let root = self.world.workspaces()[target_ws].root_tiling();
        let next_override = self.next_window_layout_override.take();
        let decision = if info.is_floating_default
            || next_override == Some(aero_cli_args::LayoutDescription::Floating)
        {
            WindowDecision::Float
        } else {
            WindowDecision::Tile
        };
        let placement = if info.is_native_fullscreen {
            WindowPlacement::NativeFullscreen {
                workspace: target_ws,
                restore_to: RestorePlacement::Tiling,
            }
        } else if info.is_minimized {
            WindowPlacement::NativeMinimized {
                restore_to: RestorePlacement::Tiling,
            }
        } else {
            match decision {
                WindowDecision::Ignore => return,
                WindowDecision::Popup => WindowPlacement::Popup,
                WindowDecision::Float => WindowPlacement::Floating {
                    workspace: target_ws,
                },
                WindowDecision::Tile => WindowPlacement::Tiling { parent: root },
                WindowDecision::Fullscreen => WindowPlacement::NativeFullscreen {
                    workspace: target_ws,
                    restore_to: RestorePlacement::Tiling,
                },
            }
        };

        let title_empty = info.title.trim().is_empty();
        let spec = NewWindowSpec {
            handle,
            pid: info.pid,
            process_start_time: info.process_start_time,
            app_id: info.app_id.clone(),
            app_name: info.app_name,
            title: info.title,
            initial_rect: info.frame,
            detected_at: at,
        };
        let Some(wk) = self.world.insert_window(spec, placement, true) else {
            return;
        };
        if !title_empty {
            self.world
                .set_window_title_hydration(wk, TitleHydrationState::Hydrated);
        }
        let wid = self.world.windows()[wk].id;
        let ws_name = self
            .world
            .window_workspace(wk)
            .map_or_else(String::new, |ws| {
                self.world.workspaces()[ws].name.as_str().to_owned()
            });
        self.hub.publish(&ServerEvent::WindowDetected {
            window_id: wid.0,
            app_id: info.app_id,
            workspace: ws_name,
        });

        if self.enabled && !self.read_only_daemon {
            self.enqueue_matching_window_detected_callbacks(wk, false);
        }
        self.emit_layout_plan();
        self.publish_state_diff_events();
    }

    fn handle_window_destroyed(&mut self, handle: PlatformWindowHandle) {
        self.hidden_handles.remove(&handle);
        self.last_dispatched_rects.remove(&handle);
        self.last_dispatched_floating.remove(&handle);
        self.unmanageable_handles.remove(&handle);
        self.geometry_fsm.remove_handle(handle);
        self.coordinator.forget_handle(handle);

        if let Some(wk) = self.world.window_by_handle(handle) {
            let wid = self.world.windows()[wk].id;
            self.fired_window_callbacks.remove(&wid);
        }
        if self.world.on_window_disappeared(handle) {
            self.emit_layout_plan();
            self.publish_state_diff_events();
        }
    }

    fn handle_window_remapped(
        &mut self,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    ) {
        let _ = self.world.remap_window_handle(old_handle, new_handle);
        if self.hidden_handles.remove(&old_handle) {
            self.hidden_handles.insert(new_handle);
        }
        if let Some(rect) = self.last_dispatched_rects.remove(&old_handle) {
            self.last_dispatched_rects.insert(new_handle, rect);
        }
        if let Some(floating) = self.last_dispatched_floating.remove(&old_handle) {
            self.last_dispatched_floating.insert(new_handle, floating);
        }
        if self.last_dispatched_focus == Some(old_handle) {
            self.last_dispatched_focus = Some(new_handle);
        }
        self.geometry_fsm.remap_handle(old_handle, new_handle);
        if let Some(pid) = self.handle_last_plan_id.remove(&old_handle) {
            self.handle_last_plan_id.insert(new_handle, pid);
        }
        let monitors = self.wal_monitor_entries();
        self.coordinator.remap_handle(
            old_handle,
            new_handle,
            self.wal_seq,
            monitors,
            self.now.0 / 1_000,
        );
    }

    fn handle_window_focused(
        &mut self,
        handle: Option<PlatformWindowHandle>,
        explicit_user_click: bool,
        at: SimInstant,
    ) {
        self.last_observed_native_focus = handle;
        if explicit_user_click {
            self.auto_unlock_on_live_activity();
        }
        // `tx_focus_guard`: absorb unsolicited OS focus events while a Lane-2 transaction is
        // suspended on an async RPC (never blocking explicit user clicks, `TDD.md §6.2.2`).
        let tx_suspended = self
            .active_tx
            .as_ref()
            .is_some_and(|tx| tx.suspended.is_some());
        if tx_suspended && !explicit_user_click {
            return;
        }
        if self
            .focus_fsm
            .should_absorb_os_focus(handle, explicit_user_click, at)
        {
            return;
        }
        let released = self.geometry_fsm.release_user_manipulating_except(handle);
        for rel_h in released {
            if let Some(rel_wk) = self.world.window_by_handle(rel_h) {
                self.world.set_window_user_manipulating(rel_wk, false);
            }
            let _ = self.last_dispatched_rects.remove(&rel_h);
        }
        let Some(h) = handle else {
            return;
        };
        let Some(wk) = self.world.window_by_handle(h) else {
            return;
        };
        let prev_focus = self.world.global_focus().window;
        let prev_mon = self.world.workspaces()[self.world.global_focus().workspace].monitor();
        if self.world.focus_window(wk, false) {
            self.last_dispatched_focus = Some(h);
            let new_focus = self.world.global_focus().window;
            let new_mon = self.world.workspaces()[self.world.global_focus().workspace].monitor();
            if self.enabled && !self.read_only_daemon {
                if prev_mon != new_mon
                    && !matches!(self.config.on_focused_monitor_changed, Shell::Empty)
                {
                    self.lane2_tx_queue.push_back(QueuedTransaction {
                        origin: TransactionOrigin::Internal,
                        shell: self.config.on_focused_monitor_changed.clone(),
                        anchor_window: None,
                        anchor_workspace: None,
                    });
                }
                if prev_focus != new_focus && !matches!(self.config.on_focus_changed, Shell::Empty)
                {
                    self.lane2_tx_queue.push_back(QueuedTransaction {
                        origin: TransactionOrigin::Internal,
                        shell: self.config.on_focus_changed.clone(),
                        anchor_window: None,
                        anchor_workspace: None,
                    });
                }
            }
            self.emit_layout_plan();
            self.publish_state_diff_events();
        }
    }

    pub(super) fn dispatch_or_defer_native_window_state(
        &mut self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) {
        if let Some(last_pkt) = self.pending_async_plans.back_mut() {
            last_pkt.after_plan_native_states.push((token, handle, op));
        } else if self.sync_plan_execution {
            self.backend
                .set_native_window_state_async(token, handle, op);
        } else {
            self.pending_async_native_states
                .push_back((token, handle, op));
        }
    }

    fn handle_window_state_changed(
        &mut self,
        handle: PlatformWindowHandle,
        is_native_fullscreen: Option<bool>,
        is_minimized: Option<bool>,
        is_app_hidden: Option<bool>,
    ) {
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        // Clear ONLY the matching pending transition variant — never clobber `PendingClose` (`M3`)!
        let clear_fs = is_native_fullscreen.is_some()
            && self.world.windows()[wk].is_pending_native_fullscreen();
        let clear_min =
            is_minimized.is_some() && self.world.windows()[wk].is_pending_native_minimize();
        if clear_fs || clear_min {
            self.world.clear_pending_transition(wk);
        }
        let cur_ws = self
            .world
            .window_workspace(wk)
            .unwrap_or(self.world.global_focus().workspace);
        let cur_placement = self.world.windows()[wk].placement();

        if is_native_fullscreen == Some(true) {
            // Idempotent when already `NativeFullscreen` (prevents follow-up OS event from
            // clobbering `restore_to` after `RpcResult`, `C1`).
            if !matches!(cur_placement, WindowPlacement::NativeFullscreen { .. }) {
                if self.hidden_handles.remove(&handle) {
                    self.coordinator.forget_handle(handle);
                }
                self.last_dispatched_rects.remove(&handle);
                self.last_dispatched_floating.remove(&handle);
                let placement = WindowPlacement::NativeFullscreen {
                    workspace: cur_ws,
                    restore_to: restore_kind_for(cur_placement),
                };
                let _ =
                    self.world
                        .set_window_placement(wk, placement, None, MruPolicy::PromoteToFront);
            }
        } else if is_minimized == Some(true) {
            if !matches!(cur_placement, WindowPlacement::NativeMinimized { .. }) {
                if self.hidden_handles.remove(&handle) {
                    self.coordinator.forget_handle(handle);
                }
                self.last_dispatched_rects.remove(&handle);
                self.last_dispatched_floating.remove(&handle);
                let placement = WindowPlacement::NativeMinimized {
                    restore_to: restore_kind_for(cur_placement),
                };
                let _ = self.world.set_window_placement(
                    wk,
                    placement,
                    None,
                    MruPolicy::PreservePosition,
                );
            }
        } else if is_app_hidden == Some(true) {
            // ONLY park `Tiling | Floating` windows into `NativeHiddenApp` — NEVER overwrite
            // `NativeFullscreen` / `NativeMinimized` / existing `NativeHiddenApp` (`C1`).
            // Note: `MacOsEngine` suppresses emitting `is_app_hidden: Some(true)` while
            // auto-unhide is active and NOT circuit-breaker suppressed (`M1`).
            if matches!(
                cur_placement,
                WindowPlacement::Tiling { .. } | WindowPlacement::Floating { .. }
            ) {
                if self.hidden_handles.remove(&handle) {
                    self.coordinator.forget_handle(handle);
                }
                self.last_dispatched_rects.remove(&handle);
                self.last_dispatched_floating.remove(&handle);
                let placement = WindowPlacement::NativeHiddenApp {
                    workspace: cur_ws,
                    restore_to: restore_kind_for(cur_placement),
                };
                let _ = self.world.set_window_placement(
                    wk,
                    placement,
                    None,
                    MruPolicy::PreservePosition,
                );
            }
        } else if is_native_fullscreen == Some(false)
            && matches!(cur_placement, WindowPlacement::NativeFullscreen { .. })
        {
            self.last_dispatched_rects.remove(&handle);
            self.last_dispatched_floating.remove(&handle);
            let placement = restored_placement_for(&self.world, wk, cur_ws);
            let _ = self
                .world
                .set_window_placement(wk, placement, None, MruPolicy::PromoteToFront);
        } else if is_minimized == Some(false)
            && matches!(cur_placement, WindowPlacement::NativeMinimized { .. })
        {
            self.last_dispatched_rects.remove(&handle);
            self.last_dispatched_floating.remove(&handle);
            let placement = restored_placement_for(&self.world, wk, cur_ws);
            let _ =
                self.world
                    .set_window_placement(wk, placement, None, MruPolicy::PreservePosition);
        } else if is_app_hidden == Some(false)
            && matches!(cur_placement, WindowPlacement::NativeHiddenApp { .. })
        {
            // ALWAYS honor `is_app_hidden == Some(false)` even after `reload-config` flips
            // `automatically-unhide-macos-hidden-apps` from `false -> true` (`C4`, `M2`).
            self.last_dispatched_rects.remove(&handle);
            self.last_dispatched_floating.remove(&handle);
            let placement = restored_placement_for(&self.world, wk, cur_ws);
            let _ =
                self.world
                    .set_window_placement(wk, placement, None, MruPolicy::PreservePosition);
        }
        self.emit_layout_plan();
        self.publish_state_diff_events();
    }

    fn handle_pointer_moved(&mut self, point: Point, at: SimInstant) {
        self.last_pointer_pos = Some(point);
        if !self.enabled || !self.config.focus_follows_mouse.enabled {
            return;
        }
        if !self
            .backend
            .capabilities()
            .contains(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
        {
            return;
        }
        if !self.focus_fsm.should_fire_ffm(point, at) {
            return;
        }
        let Some(mk) = monitor_at_point(&self.world, point) else {
            return;
        };
        let ws = self.world.monitors()[mk].visible_workspace();
        let root = self.world.workspaces()[ws].root_tiling();
        let target = self.world.find_tiling_window_at_point(root, point, false);
        if let Some(wk) = target {
            if self.world.global_focus().window != Some(wk) && self.world.focus_window(wk, false) {
                self.emit_layout_plan();
                self.publish_state_diff_events();
            }
        }
    }

    fn reduce_apply_outcome(&mut self, outcome: ApplyOutcome) {
        match outcome {
            ApplyOutcome::FocusApplied { focus_gen, target } => {
                self.last_observed_native_focus = target;
                self.focus_fsm.on_focus_applied(focus_gen, self.now);
            }
            ApplyOutcome::WindowGone { handle, .. } => {
                // Ignore stale `WindowGone` if the window was already remapped to a new handle (`TDD.md §6.4`).
                if self.world.window_by_handle(handle).is_none() {
                    return;
                }
                self.handle_window_destroyed(handle);
            }
            ApplyOutcome::AccessDenied { handle, .. } => {
                // Mark `Unmanageable(AccessDenied)` & remove from tiling tree (no blank gap, `TDD.md §6.4`).
                self.unmanageable_handles
                    .insert(handle, UnmanageableReason::AccessDenied);
                self.hidden_handles.remove(&handle);
                self.last_dispatched_rects.remove(&handle);
                self.last_dispatched_floating.remove(&handle);
                self.geometry_fsm.remove_handle(handle);
                self.coordinator.forget_handle(handle);
                if let Some(wk) = self.world.window_by_handle(handle) {
                    self.world.set_window_manageability(
                        wk,
                        Manageability::Unmanageable(UnmanageableReason::AccessDenied),
                    );
                    let _ = self.world.remove_window(wk);
                    self.emit_layout_plan();
                    self.publish_state_diff_events();
                }
            }
            ApplyOutcome::WalFailed {
                plan_id,
                wal_seq,
                reason,
            } => {
                // Fail-safe: Stage B hides were aborted! Roll back `hidden_handles` so Brain
                // never believes those windows were hidden (`TDD.md §6.2.3, §6.4`).
                self.wal_warning_active = Some(format!(
                    "WAL commit failed (plan={plan_id}, wal_seq={wal_seq}): {reason}"
                ));
                if let Some(aborted_hides) = self.plan_hidden_handles.remove(&plan_id) {
                    for h in aborted_hides {
                        // Only roll back handles not already superseded by a newer plan!
                        if self.handle_last_plan_id.get(&h).copied() == Some(plan_id) {
                            self.hidden_handles.remove(&h);
                            self.geometry_fsm.remove_handle(h);
                        }
                    }
                }
            }
            ApplyOutcome::HandleRemapped {
                old_handle,
                new_handle,
            } => {
                self.handle_window_remapped(old_handle, new_handle);
                // Transition interrupted `Applying` geometry FSM cleanly to `Idle` (`H5`).
                let tol = self.tolerance_for_handle(Some(new_handle));
                let _ = self.geometry_fsm.on_apply_outcome(
                    &ApplyOutcome::HandleRemapped {
                        old_handle,
                        new_handle,
                    },
                    tol,
                    self.now,
                );
            }
            other => {
                let tol = self.tolerance_for_handle(outcome_handle(&other));
                match self.geometry_fsm.on_apply_outcome(&other, tol, self.now) {
                    GeometryOutcomeAction::EnteredClamped { min_size } => {
                        if let Some(h) = outcome_handle(&other) {
                            if let Some(wk) = self.world.window_by_handle(h) {
                                self.world.set_window_manageability(
                                    wk,
                                    Manageability::Clamped { min_size },
                                );
                            }
                        }
                    }
                    GeometryOutcomeAction::ClearedClamped => {
                        if let Some(h) = outcome_handle(&other) {
                            if let Some(wk) = self.world.window_by_handle(h) {
                                self.world
                                    .set_window_manageability(wk, Manageability::Managed);
                            }
                        }
                    }
                    GeometryOutcomeAction::NeedsRetry => {
                        if let Some(h) = outcome_handle(&other) {
                            let _ = self.last_dispatched_rects.remove(&h);
                            self.emit_layout_plan();
                        }
                    }
                    GeometryOutcomeAction::None => {}
                }
            }
        }
    }

    fn drain_background(&mut self) -> bool {
        let mut did_work = false;
        let geom_items: Vec<_> = std::mem::take(&mut self.bg_geometry).into_iter().collect();
        for (handle, (rect, left_mouse_down, at)) in geom_items {
            did_work = true;
            self.advance_now(at);
            let is_focused = self
                .world
                .global_focus()
                .window
                .and_then(|wk| self.world.windows()[wk].platform_handle())
                == Some(handle);
            let tol = self.tolerance_for_handle(Some(handle));
            match self.geometry_fsm.on_geometry_observed(
                handle,
                rect,
                left_mouse_down,
                is_focused,
                tol,
                at,
            ) {
                GeometryObservationAction::Absorb => {}
                GeometryObservationAction::EnterUserDrag => {
                    if let Some(wk) = self.world.window_by_handle(handle) {
                        self.world.set_window_user_manipulating(wk, true);
                    }
                }
                GeometryObservationAction::CommitUserDrag { final_rect } => {
                    self.commit_user_drag(handle, final_rect);
                }
                GeometryObservationAction::TriggerRelayout => {
                    if let Some(wk) = self.world.window_by_handle(handle) {
                        self.world
                            .set_window_manageability(wk, Manageability::Managed);
                        if matches!(
                            self.world.windows()[wk].placement(),
                            WindowPlacement::Floating { .. }
                        ) {
                            self.world.set_window_floating_rect(wk, rect);
                            self.last_dispatched_rects.insert(handle, rect);
                            continue;
                        }
                    }
                    let _ = self.last_dispatched_rects.remove(&handle);
                    self.emit_layout_plan();
                }
            }
        }

        let title_items: Vec<_> = std::mem::take(&mut self.bg_titles).into_iter().collect();
        for (handle, (title, at)) in title_items {
            did_work = true;
            self.advance_now(at);
            self.handle_window_title_changed(handle, title, at);
        }

        if let Some(_epoch) = self.bg_full_refresh_epoch.take() {
            did_work = true;
            self.world.refresh_model();
            self.emit_layout_plan();
        }
        did_work
    }

    fn handle_window_title_changed(
        &mut self,
        handle: PlatformWindowHandle,
        title: String,
        at: SimInstant,
    ) {
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        let was_unhydrated = match self.world.windows()[wk].title_hydration {
            TitleHydrationState::Unhydrated { detected_at } => {
                at.0.saturating_sub(detected_at.0) <= TITLE_HYDRATION_WINDOW_US
            }
            TitleHydrationState::Hydrated => false,
        };
        self.world.set_window_title(wk, title);
        if was_unhydrated && !self.world.windows()[wk].title.trim().is_empty() {
            self.world
                .set_window_title_hydration(wk, TitleHydrationState::Hydrated);
            // Fire at most once strictly for un-fired title-referencing callbacks (`TDD.md §6.2.2`).
            self.enqueue_matching_window_detected_callbacks(wk, true);
        }
    }

    fn enqueue_matching_window_detected_callbacks(
        &mut self,
        wk: WindowKey,
        title_hydration_only: bool,
    ) {
        if !self.enabled || self.read_only_daemon {
            return;
        }
        let Some(win) = self.world.windows().get(wk) else {
            return;
        };
        let wid = win.id;
        let ctx = FormatContext {
            world: &self.world,
            profile: self.profile,
            during_startup: self.during_startup,
        };
        let mut to_run: Vec<Shell<CmdArgs>> = Vec::new();
        let fired_set = self.fired_window_callbacks.entry(wid).or_default();

        for (idx, cb) in self.config.on_window_detected.iter().enumerate() {
            if fired_set.contains(&idx) {
                continue;
            }
            if title_hydration_only && !callback_references_window_title(cb) {
                continue;
            }
            if callback_matches_window(&ctx, cb, wk) {
                fired_set.insert(idx);
                to_run.push(cb.run.clone());
                if !cb.check_further_callbacks {
                    break;
                }
            }
        }
        for shell in to_run {
            self.lane2_tx_queue.push_back(QueuedTransaction {
                origin: TransactionOrigin::WindowDetected { window_id: wid },
                shell,
                anchor_window: Some(wid),
                anchor_workspace: None,
            });
        }
    }

    fn commit_user_drag(&mut self, handle: PlatformWindowHandle, final_rect: Rect) {
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        self.world.set_window_user_manipulating(wk, false);
        match self.world.windows()[wk].placement() {
            WindowPlacement::Floating { .. } => {
                self.world.set_window_floating_rect(wk, final_rect);
            }
            WindowPlacement::Tiling { .. } => {
                // Re-snap tiling window back to its managed tile rect (or updated weights).
                let _ = self.last_dispatched_rects.remove(&handle);
                self.emit_layout_plan();
            }
            _ => {}
        }
    }

    // --- Lane-2 Serialized ShellTransaction Engine (`TDD.md §6.2.1–§6.2.2`) ---

    fn drive_lane2(&mut self) {
        loop {
            if self.active_tx.is_none() {
                let Some(next) = self.lane2_tx_queue.pop_front() else {
                    break;
                };
                self.active_tx = Some(ActiveTransaction::new(next));
            }

            if self
                .active_tx
                .as_ref()
                .is_some_and(|tx| tx.suspended.is_some())
            {
                break;
            }

            if !self.step_active_transaction() {
                break;
            }
        }
    }

    fn step_active_transaction(&mut self) -> bool {
        let Some(mut tx) = self.active_tx.take() else {
            return false;
        };

        while let Some(frame) = tx.frames.pop() {
            match self.step_shell_frame(&mut tx, frame) {
                FrameStepControl::Continue => {}
                FrameStepControl::Abort => break,
                FrameStepControl::Suspended => {
                    self.active_tx = Some(tx);
                    return false;
                }
            }
        }

        // Transaction finished: flush final layout plan, publish diff events, and reply!
        self.emit_layout_plan();
        self.publish_state_diff_events();
        if let TransactionOrigin::Ipc { request_id, .. } = tx.origin {
            let answer = ServerAnswer {
                exit_code: tx.last_exit_code,
                stdout: tx.stdout_acc,
                stderr: tx.stderr_acc,
                server_version_and_hash: self.server_version_and_hash.clone(),
                data: None,
            };
            self.push_ipc_reply(request_id, answer);
        }
        true
    }

    fn step_shell_frame(
        &mut self,
        tx: &mut ActiveTransaction,
        frame: ShellFrame,
    ) -> FrameStepControl {
        match frame {
            ShellFrame::RestoreAnchor {
                prev_window,
                prev_workspace,
            } => {
                tx.anchor_window = prev_window;
                tx.anchor_workspace = prev_workspace;
                FrameStepControl::Continue
            }
            ShellFrame::RestoreHookResult {
                saved_exit_code,
                saved_last_stdout,
                saved_pipe_input,
            } => {
                tx.last_exit_code = saved_exit_code;
                tx.last_stdout = saved_last_stdout;
                tx.pipe_input = saved_pipe_input;
                FrameStepControl::Continue
            }
            ShellFrame::SeqRest {
                mut remaining,
                depth,
            } => {
                if let Some(next_shell) = remaining.pop_front() {
                    if !remaining.is_empty() {
                        tx.frames.push(ShellFrame::SeqRest { remaining, depth });
                    }
                    tx.frames.push(ShellFrame::ExecShell {
                        shell: next_shell,
                        depth,
                    });
                }
                FrameStepControl::Continue
            }
            ShellFrame::AndRest {
                mut remaining,
                depth,
            } => {
                if tx.last_exit_code == 0 {
                    if let Some(next_shell) = remaining.pop_front() {
                        if !remaining.is_empty() {
                            tx.frames.push(ShellFrame::AndRest { remaining, depth });
                        }
                        tx.frames.push(ShellFrame::ExecShell {
                            shell: next_shell,
                            depth,
                        });
                    }
                }
                FrameStepControl::Continue
            }
            ShellFrame::OrRest {
                mut remaining,
                depth,
            } => {
                if tx.last_exit_code != 0 {
                    if let Some(next_shell) = remaining.pop_front() {
                        if !remaining.is_empty() {
                            tx.frames.push(ShellFrame::OrRest { remaining, depth });
                        }
                        tx.frames.push(ShellFrame::ExecShell {
                            shell: next_shell,
                            depth,
                        });
                    }
                }
                FrameStepControl::Continue
            }
            ShellFrame::PipeRest {
                remaining,
                rightmost_nonzero,
                saved_pipe_input,
                depth,
            } => Self::step_pipe_rest_frame(
                tx,
                remaining,
                rightmost_nonzero,
                saved_pipe_input,
                depth,
            ),
            ShellFrame::ExecShell { shell, depth } => self.exec_shell_node(tx, shell, depth),
        }
    }

    fn step_pipe_rest_frame(
        tx: &mut ActiveTransaction,
        mut remaining: VecDeque<Shell<CmdArgs>>,
        mut rightmost_nonzero: i32,
        saved_pipe_input: String,
        depth: usize,
    ) -> FrameStepControl {
        if tx.last_exit_code != 0 {
            rightmost_nonzero = tx.last_exit_code;
        }
        if let Some(next_shell) = remaining.pop_front() {
            let is_last_stage = remaining.is_empty();
            tx.pipe_input = std::mem::take(&mut tx.pipe_stage_stdout);
            if is_last_stage {
                tx.pipe_capture_depth = tx.pipe_capture_depth.saturating_sub(1);
            }
            tx.frames.push(ShellFrame::PipeRest {
                remaining,
                rightmost_nonzero,
                saved_pipe_input,
                depth,
            });
            tx.frames.push(ShellFrame::ExecShell {
                shell: next_shell,
                depth,
            });
        } else {
            tx.pipe_input = saved_pipe_input;
            if rightmost_nonzero != 0 {
                tx.last_exit_code = rightmost_nonzero;
            }
        }
        FrameStepControl::Continue
    }

    fn exec_shell_node(
        &mut self,
        tx: &mut ActiveTransaction,
        shell: Shell<CmdArgs>,
        depth: usize,
    ) -> FrameStepControl {
        if depth > MAX_TX_RECURSION_DEPTH {
            tx.last_exit_code = ExitCode::Error.as_i32();
            append_line(
                &mut tx.stderr_acc,
                "Maximum callback/shell recursion depth (16) exceeded",
            );
            return FrameStepControl::Abort;
        }
        tx.current_depth = depth;
        match shell {
            Shell::Empty => {
                tx.last_exit_code = 0;
                FrameStepControl::Continue
            }
            Shell::Seq(items) => {
                push_list_frames(&mut tx.frames, items, depth, |remaining, d| {
                    ShellFrame::SeqRest {
                        remaining,
                        depth: d,
                    }
                });
                FrameStepControl::Continue
            }
            Shell::And(items) => {
                push_list_frames(&mut tx.frames, items, depth, |remaining, d| {
                    ShellFrame::AndRest {
                        remaining,
                        depth: d,
                    }
                });
                FrameStepControl::Continue
            }
            Shell::Or(items) => {
                push_list_frames(&mut tx.frames, items, depth, |remaining, d| {
                    ShellFrame::OrRest {
                        remaining,
                        depth: d,
                    }
                });
                FrameStepControl::Continue
            }
            Shell::Pipe(items) => {
                let mut rem: VecDeque<_> = items.into_iter().collect();
                if let Some(first) = rem.pop_front() {
                    if !rem.is_empty() {
                        tx.pipe_capture_depth = tx.pipe_capture_depth.saturating_add(1);
                        let saved_pipe_input = tx.pipe_input.clone();
                        tx.frames.push(ShellFrame::PipeRest {
                            remaining: rem,
                            rightmost_nonzero: 0,
                            saved_pipe_input,
                            depth,
                        });
                    }
                    tx.frames.push(ShellFrame::ExecShell {
                        shell: first,
                        depth,
                    });
                }
                FrameStepControl::Continue
            }
            Shell::Cmd(cmd) => self.exec_leaf_cmd_in_tx(tx, &cmd, depth),
        }
    }

    fn exec_leaf_cmd_in_tx(
        &mut self,
        tx: &mut ActiveTransaction,
        cmd: &CmdArgs,
        depth: usize,
    ) -> FrameStepControl {
        tx.cmds_executed = tx.cmds_executed.saturating_add(1);
        if tx.cmds_executed > MAX_TX_COMMANDS {
            tx.last_exit_code = ExitCode::Error.as_i32();
            append_line(
                &mut tx.stderr_acc,
                "Maximum commands per transaction (1024) exceeded",
            );
            return FrameStepControl::Abort;
        }
        let prev_focus = self.world.global_focus().window;
        let prev_mon = self.world.workspaces()[self.world.global_focus().workspace].monitor();
        match self.execute_single_cmd(cmd, tx) {
            CmdStepOutcome::Finished {
                exit_code,
                stdout,
                stderr,
            } => {
                record_cmd_output(tx, exit_code, &stdout, &stderr);
                self.after_single_cmd_refresh(cmd, prev_focus, prev_mon, tx);
                FrameStepControl::Continue
            }
            CmdStepOutcome::PushShell {
                shell: sub_shell,
                anchor_window,
                anchor_workspace,
                increment_depth,
            } => {
                let next_depth = if increment_depth { depth + 1 } else { depth };
                if anchor_window.is_some() || anchor_workspace.is_some() {
                    tx.frames.push(ShellFrame::RestoreAnchor {
                        prev_window: tx.anchor_window,
                        prev_workspace: tx.anchor_workspace.clone(),
                    });
                    if anchor_window.is_some() {
                        tx.anchor_window = anchor_window;
                    }
                    if anchor_workspace.is_some() {
                        tx.anchor_workspace = anchor_workspace;
                    }
                }
                tx.frames.push(ShellFrame::ExecShell {
                    shell: sub_shell,
                    depth: next_depth,
                });
                FrameStepControl::Continue
            }
            CmdStepOutcome::Suspend {
                token,
                kind,
                pid_hint,
            } => {
                // Flush accumulated layout diff BEFORE suspending (`TDD.md §6.2.2`).
                self.emit_layout_plan();
                self.publish_state_diff_events();
                tx.suspended = Some(SuspendedRpc {
                    token,
                    kind,
                    deadline: self.now.saturating_add_us(RPC_TIMEOUT_US),
                    pid_hint,
                });
                FrameStepControl::Suspended
            }
        }
    }

    fn after_single_cmd_refresh(
        &mut self,
        cmd: &CmdArgs,
        prev_focus: Option<WindowKey>,
        prev_mon: aero_core::MonitorKey,
        tx: &mut ActiveTransaction,
    ) {
        if cmd.kind().should_reset_closed_windows_cache() {
            self.world.reset_closed_windows_cache();
        }
        self.world.refresh_model();

        // Enqueue `on-focus-changed` / `on-focused-monitor-changed` wrapped in `RestoreHookResult`
        // so hook exit codes/stdout NEVER corrupt the caller's `&&`/`||`/`|` control flow (`TDD.md §6.2.2`).
        let new_focus = self.world.global_focus().window;
        let new_mon = self.world.workspaces()[self.world.global_focus().workspace].monitor();
        let want_mon = prev_mon != new_mon
            && !matches!(self.config.on_focused_monitor_changed, Shell::Empty)
            && !self.read_only_daemon;
        let want_focus = prev_focus != new_focus
            && !matches!(self.config.on_focus_changed, Shell::Empty)
            && !self.read_only_daemon;
        if want_mon || want_focus {
            tx.frames.push(ShellFrame::RestoreHookResult {
                saved_exit_code: tx.last_exit_code,
                saved_last_stdout: tx.last_stdout.clone(),
                saved_pipe_input: tx.pipe_input.clone(),
            });
            if want_mon {
                tx.frames.push(ShellFrame::ExecShell {
                    shell: self.config.on_focused_monitor_changed.clone(),
                    depth: tx.current_depth + 1,
                });
            }
            if want_focus {
                tx.frames.push(ShellFrame::ExecShell {
                    shell: self.config.on_focus_changed.clone(),
                    depth: tx.current_depth + 1,
                });
            }
        }
    }

    fn resume_suspended_rpc(
        &mut self,
        token: CommandToken,
        result: Result<RpcPayload, PlatformError>,
    ) {
        let Some(mut tx) = self.active_tx.take() else {
            log_unmatched_rpc_result(&result);
            return;
        };
        let Some(rpc) = tx.suspended.take() else {
            log_unmatched_rpc_result(&result);
            self.active_tx = Some(tx);
            return;
        };
        if rpc.token != token {
            log_unmatched_rpc_result(&result);
            tx.suspended = Some(rpc);
            self.active_tx = Some(tx);
            return;
        }
        if matches!(result, Err(PlatformError::Timeout)) {
            if let Some(pid) = rpc.pid_hint {
                self.record_hung_app_timeout(pid);
            }
        } else if let Some(pid) = rpc.pid_hint {
            self.hung_app_backoff.remove(&pid);
        }

        self.apply_rpc_payload(&mut tx, rpc.kind, result);
        self.active_tx = Some(tx);
    }

    fn apply_rpc_payload(
        &mut self,
        tx: &mut ActiveTransaction,
        kind: PendingRpcKind,
        result: Result<RpcPayload, PlatformError>,
    ) {
        match (kind, result) {
            (
                PendingRpcKind::SetActiveMode { target_mode },
                Ok(RpcPayload::BindingsApplied { warnings, .. }),
            ) => self.apply_mode_bindings_applied(tx, target_mode, &warnings),
            (
                PendingRpcKind::CloseWindow { window_key },
                Ok(RpcPayload::CloseDispatched { closed }),
            ) => {
                if closed {
                    record_cmd_output(tx, 0, "", "");
                } else {
                    self.world.clear_pending_transition(window_key);
                    record_cmd_output(
                        tx,
                        ExitCode::Error.as_i32(),
                        "",
                        "Failed to close target window",
                    );
                }
            }
            (PendingRpcKind::CloseWindow { window_key }, Err(err)) => {
                self.world.clear_pending_transition(window_key);
                let msg = format!("Platform RPC failed: {err}");
                record_cmd_output(tx, ExitCode::Error.as_i32(), "", &msg);
            }
            (PendingRpcKind::DebugWindow { handle }, Ok(RpcPayload::WindowDebugInfo(mut out))) => {
                if let Some(reason) = self.unmanageable_handles.get(&handle) {
                    let _ = write!(out, "\nmanageability: Unmanageable({reason:?})");
                }
                if let Some(st) = self.geometry_fsm.state(handle) {
                    let _ = write!(out, "\ngeometry_fsm: {st:?}");
                }
                record_cmd_output(tx, 0, &out, "");
            }
            (PendingRpcKind::Volume, Ok(RpcPayload::VolumeAdjusted { .. })) => {
                record_cmd_output(tx, 0, "", "");
            }
            (
                PendingRpcKind::QueryPointerForMoveMouse {
                    target,
                    fail_if_noop,
                },
                Ok(RpcPayload::PointerPosition(pt)),
            ) => {
                self.last_pointer_pos = Some(pt);
                let (code, err) =
                    self.apply_move_mouse_with_pointer(target, fail_if_noop, Some(pt));
                record_cmd_output(tx, code, "", &err);
            }
            (
                PendingRpcKind::FetchTitlesThenResume {
                    cmd,
                    requested_handles,
                },
                Ok(RpcPayload::WindowTitles(entries)),
            ) => self.apply_fetched_titles_and_resume(tx, cmd, &requested_handles, entries),
            (PendingRpcKind::ReloadConfig { .. }, Err(err)) => {
                let msg = format!("Config reload timed out or failed: {err}");
                record_cmd_output(tx, ExitCode::Error.as_i32(), &msg, "");
            }
            (
                PendingRpcKind::SetNativeWindowState {
                    window_key,
                    handle,
                    op,
                    fail_if_noop,
                },
                res,
            ) => self.apply_native_window_state_applied(
                tx,
                window_key,
                handle,
                op,
                fail_if_noop,
                res,
            ),
            (_, Err(err)) => {
                let msg = format!("Platform RPC failed: {err}");
                record_cmd_output(tx, ExitCode::Error.as_i32(), "", &msg);
            }
            (_, Ok(_unexpected)) => {
                record_cmd_output(
                    tx,
                    ExitCode::Error.as_i32(),
                    "",
                    "Mismatched platform RPC payload",
                );
            }
        }
    }

    fn apply_mode_bindings_applied(
        &mut self,
        tx: &mut ActiveTransaction,
        target_mode: String,
        warnings: &[String],
    ) {
        // Commit `active_mode` ONLY after `set_active_bindings_async` returns `Ok` (`TDD.md §6.2.2`)!
        self.active_mode = Some(target_mode.clone());
        self.hub.publish(&ServerEvent::ModeChanged {
            mode: Some(target_mode),
        });
        let stderr = warnings.join("\n");
        record_cmd_output(tx, 0, "", &stderr);
        if !matches!(self.config.on_mode_changed, Shell::Empty) && !self.read_only_daemon {
            tx.frames.push(ShellFrame::RestoreHookResult {
                saved_exit_code: tx.last_exit_code,
                saved_last_stdout: tx.last_stdout.clone(),
                saved_pipe_input: tx.pipe_input.clone(),
            });
            tx.frames.push(ShellFrame::ExecShell {
                shell: self.config.on_mode_changed.clone(),
                depth: tx.current_depth + 1,
            });
        }
    }

    fn apply_fetched_titles_and_resume(
        &mut self,
        tx: &mut ActiveTransaction,
        cmd: CmdArgs,
        requested_handles: &[PlatformWindowHandle],
        entries: Vec<(PlatformWindowHandle, Option<String>)>,
    ) {
        for (handle, maybe_title) in entries {
            if let Some(wk) = self.world.window_by_handle(handle) {
                if let Some(title) = maybe_title {
                    self.world.set_window_title(wk, title);
                }
                self.world
                    .set_window_title_hydration(wk, TitleHydrationState::Hydrated);
            }
        }
        // Always mark ALL requested handles Hydrated (even if backend omitted them or
        // returned `None`) so resuming `cmd` never loops infinitely!
        for &handle in requested_handles {
            if let Some(wk) = self.world.window_by_handle(handle) {
                self.world
                    .set_window_title_hydration(wk, TitleHydrationState::Hydrated);
            }
        }
        tx.frames.push(ShellFrame::ExecShell {
            shell: Shell::Cmd(cmd),
            depth: tx.current_depth,
        });
    }

    pub(super) fn cancel_active_transaction(&mut self, reason: &str) {
        if let Some(tx) = self.active_tx.take() {
            if let Some(rpc) = tx.suspended {
                match rpc.kind {
                    PendingRpcKind::CloseWindow { window_key }
                    | PendingRpcKind::SetNativeWindowState { window_key, .. } => {
                        self.world.clear_pending_transition(window_key);
                    }
                    _ => {}
                }
            }
            if let TransactionOrigin::Ipc { request_id, .. } = tx.origin {
                self.push_ipc_reply(
                    request_id,
                    ServerAnswer::fail(reason, &self.server_version_and_hash),
                );
            }
        }
    }

    fn reconcile_native_window_placement(
        &mut self,
        window_key: WindowKey,
        fallback_handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
        active: bool,
    ) {
        if !self.world.windows().contains_key(window_key) {
            return;
        }
        // Always consult live handle in case `experimental-native-tabs` remapped mid-RPC (`M2`).
        let live_handle = self.world.windows()[window_key]
            .platform_handle()
            .unwrap_or(fallback_handle);
        let cur_ws = self
            .world
            .window_workspace(window_key)
            .unwrap_or(self.world.global_focus().workspace);
        let cur_placement = self.world.windows()[window_key].placement();

        // Reconcile `WorldState` placement against live `active` even when `changed == false`
        // (repairs drift and ensures `emit_layout_plan()` runs after clearing pending state, `M3`).
        let next = match (op, active) {
            (NativeWindowStateOp::SetFullscreen(_), true)
                if !matches!(cur_placement, WindowPlacement::NativeFullscreen { .. }) =>
            {
                Some((
                    true,
                    WindowPlacement::NativeFullscreen {
                        workspace: cur_ws,
                        restore_to: restore_kind_for(cur_placement),
                    },
                    MruPolicy::PromoteToFront,
                ))
            }
            (NativeWindowStateOp::SetFullscreen(_), false)
                if matches!(cur_placement, WindowPlacement::NativeFullscreen { .. }) =>
            {
                Some((
                    false,
                    restored_placement_for(&self.world, window_key, cur_ws),
                    MruPolicy::PromoteToFront,
                ))
            }
            (NativeWindowStateOp::Minimize, true)
                if !matches!(cur_placement, WindowPlacement::NativeMinimized { .. }) =>
            {
                Some((
                    true,
                    WindowPlacement::NativeMinimized {
                        restore_to: restore_kind_for(cur_placement),
                    },
                    MruPolicy::PreservePosition,
                ))
            }
            (NativeWindowStateOp::Minimize, false)
                if matches!(cur_placement, WindowPlacement::NativeMinimized { .. }) =>
            {
                Some((
                    false,
                    restored_placement_for(&self.world, window_key, cur_ws),
                    MruPolicy::PreservePosition,
                ))
            }
            _ => None,
        };
        if let Some((forget_hidden, placement, mru)) = next {
            if forget_hidden && self.hidden_handles.remove(&live_handle) {
                self.coordinator.forget_handle(live_handle);
            }
            self.last_dispatched_rects.remove(&live_handle);
            self.last_dispatched_floating.remove(&live_handle);
            let _ = self
                .world
                .set_window_placement(window_key, placement, None, mru);
        }
        self.emit_layout_plan();
        self.publish_state_diff_events();
    }

    fn apply_native_window_state_applied(
        &mut self,
        tx: &mut ActiveTransaction,
        window_key: WindowKey,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
        fail_if_noop: bool,
        result: Result<RpcPayload, PlatformError>,
    ) {
        self.world.clear_pending_transition(window_key);
        match result {
            Ok(RpcPayload::NativeWindowStateApplied { changed, active }) => {
                self.reconcile_native_window_placement(window_key, handle, op, active);
                if !changed && fail_if_noop {
                    record_cmd_output(
                        tx,
                        ExitCode::Error.as_i32(),
                        "",
                        "Native window state unchanged",
                    );
                } else {
                    record_cmd_output(tx, 0, "", "");
                }
            }
            Err(err) => {
                self.emit_layout_plan();
                let msg = format!("Platform RPC failed: {err}");
                record_cmd_output(tx, ExitCode::Error.as_i32(), "", &msg);
            }
            Ok(_) => {
                self.emit_layout_plan();
                record_cmd_output(
                    tx,
                    ExitCode::Error.as_i32(),
                    "",
                    "Mismatched platform RPC payload",
                );
            }
        }
    }

    fn record_hung_app_timeout(&mut self, pid: u32) {
        let count = self
            .hung_app_backoff
            .get(&pid)
            .map_or(0, |(c, _)| *c)
            .saturating_add(1);
        let idx = usize::try_from(count.saturating_sub(1))
            .unwrap_or(HUNG_APP_BACKOFF_US.len() - 1)
            .min(HUNG_APP_BACKOFF_US.len() - 1);
        let until = self.now.saturating_add_us(HUNG_APP_BACKOFF_US[idx]);
        self.hung_app_backoff.insert(pid, (count, until));
    }

    // --- Layout Plan Builder & Staging (`TDD.md §6.2.3, §6.3`) ---

    pub(super) fn emit_layout_plan(&mut self) {
        if !self.enabled {
            return;
        }
        self.world.refresh_model();
        self.tx_gen = self.tx_gen.saturating_add(1);
        let tx_gen = self.tx_gen;
        let diff = self.collect_layout_diff(tx_gen);

        let desired_focus = self
            .world
            .global_focus()
            .window
            .and_then(|wk| self.world.windows().get(wk))
            .and_then(aero_core::WindowNode::platform_handle);
        let focus_op = if desired_focus != self.last_dispatched_focus || !diff.hides.is_empty() {
            self.focus_gen = self.focus_gen.saturating_add(1);
            self.last_dispatched_focus = desired_focus;
            self.focus_fsm.arm_focus_plan(
                desired_focus,
                self.focus_gen,
                diff.suppress_focus_from_hiding.clone(),
                self.now,
            );
            Some(FocusOp {
                target: desired_focus,
                focus_gen: self.focus_gen,
                raise: true,
            })
        } else {
            None
        };

        let warp_pointer = self.pending_warp_pointer.take();
        if let Some(p) = warp_pointer {
            self.last_pointer_pos = Some(p);
        }
        if !diff.show_and_move.is_empty()
            || !diff.hides.is_empty()
            || focus_op.is_some()
            || warp_pointer.is_some()
        {
            self.focus_fsm
                .arm_layout_ffm_cooldown(self.now, self.last_pointer_pos);
        }

        let plan_id = self.plan_id.saturating_add(1);
        let wal_seq = if diff.hides.is_empty() {
            self.wal_seq
        } else {
            self.wal_seq = self.wal_seq.saturating_add(1);
            self.wal_seq
        };

        let plan = DesiredLayoutPlan {
            plan_id,
            wal_seq,
            topology_epoch: self.topology_epoch,
            show_and_move: diff.show_and_move,
            hides: diff.hides,
            recovery_entries: diff.recovery_entries,
            focus: focus_op,
            warp_pointer,
            suppress_focus_from_hiding: diff.suppress_focus_from_hiding,
        };
        if plan.is_empty() {
            return;
        }
        self.dispatch_built_plan(plan);
    }

    #[allow(clippy::too_many_lines)]
    fn collect_layout_diff(&mut self, tx_gen: u64) -> LayoutDiffBatch {
        let hide_method = hide_method_for_profile(self.profile);
        let mut diff = LayoutDiffBatch::default();

        let mut win_keys: Vec<WindowKey> = self.world.windows().keys().collect();
        win_keys.sort_by_key(|&wk| self.world.windows()[wk].id);

        for wk in win_keys {
            let win = &self.world.windows()[wk];
            if !win.is_focusable_inhabited() {
                continue;
            }
            let Some(handle) = win.platform_handle() else {
                continue;
            };
            if self.unmanageable_handles.contains_key(&handle) {
                continue;
            }
            let Some(ws) = self.world.window_workspace(wk) else {
                continue;
            };
            let visible = self.world.is_workspace_visible(ws);
            let mon_info = &self.world.monitors()[self.world.workspaces()[ws].monitor()].info;
            let tol = geometry_tolerance_px(mon_info.coord_space, mon_info.scale_factor, 0);

            if visible {
                let (target_rect, is_floating) = match win.placement() {
                    WindowPlacement::Tiling { .. } => (
                        win.last_physical_rect.unwrap_or(win.last_restore_rect),
                        false,
                    ),
                    WindowPlacement::Floating { .. } => {
                        (win.floating_rect.unwrap_or(win.last_restore_rect), true)
                    }
                    _ => continue,
                };
                let was_hidden = self.hidden_handles.contains(&handle);
                // Do not emit `AXPosition`/`AXSize` moves against an already-visible window while
                // a native fullscreen/minimize transition RPC is in flight (`H1`).
                if win.is_pending_native_transition() && !was_hidden {
                    continue;
                }
                let prev_rect = self.last_dispatched_rects.get(&handle).copied();
                let prev_floating = self.last_dispatched_floating.get(&handle).copied();
                if (was_hidden
                    || prev_rect != Some(target_rect)
                    || prev_floating != Some(is_floating))
                    && self.geometry_fsm.prepare_set_frame(SetFrameRequest {
                        handle,
                        tx_gen,
                        req_rect: target_rect,
                        prev_rect,
                        cross_dpi: false,
                        tolerance: tol,
                        now: self.now,
                    })
                {
                    if was_hidden {
                        self.hidden_handles.remove(&handle);
                    }
                    self.last_dispatched_rects.insert(handle, target_rect);
                    self.last_dispatched_floating.insert(handle, is_floating);
                    diff.show_and_move.push(WindowShowMoveOp {
                        handle,
                        tx_gen,
                        topology_epoch: self.topology_epoch,
                        unhide: was_hidden,
                        target_rect,
                        is_floating,
                        cross_dpi_move: false,
                    });
                }
            } else if matches!(
                win.placement(),
                WindowPlacement::Tiling { .. } | WindowPlacement::Floating { .. }
            ) && !self.hidden_handles.contains(&handle)
                && !win.is_pending_native_transition()
            {
                let restore_rect = win
                    .last_physical_rect
                    .or(win.floating_rect)
                    .unwrap_or(win.last_restore_rect);
                let park_pos = if hide_method == HideMethod::CornerPark {
                    let all_monitors: Vec<MonitorInfo> = self
                        .world
                        .monitor_order()
                        .iter()
                        .map(|&mk| self.world.monitors()[mk].info.clone())
                        .collect();
                    let win_size = match win.manageability {
                        Manageability::Clamped { min_size } => aero_platform::Size::new(
                            restore_rect.width.max(min_size.width),
                            restore_rect.height.max(min_size.height),
                        ),
                        _ => aero_platform::Size::new(restore_rect.width, restore_rect.height),
                    };
                    Some(
                        self.backend
                            .plan_corner_park_position(
                                mon_info,
                                &all_monitors,
                                win_size,
                                &win.app_id,
                            )
                            .unwrap_or_else(|| {
                                Point::new(
                                    mon_info.work_area.right().saturating_sub(1),
                                    mon_info.work_area.bottom().saturating_sub(1),
                                )
                            }),
                    )
                } else {
                    None
                };
                self.hidden_handles.insert(handle);
                self.geometry_fsm.on_hide(handle, tx_gen);
                if diff.suppress_focus_from_hiding.len() < 8 {
                    diff.suppress_focus_from_hiding.push(handle);
                }
                diff.hides.push(WindowHideOp {
                    handle,
                    tx_gen,
                    topology_epoch: self.topology_epoch,
                    method: hide_method,
                    park_position: park_pos,
                    restore_rect,
                });
                diff.recovery_entries.push(RecoveryEntry {
                    handle,
                    pid: win.pid,
                    process_start_time: win.process_start_time,
                    restore_rect,
                    parked_corner_pos: park_pos,
                    hide_method,
                    taskbar_removed: hide_method == HideMethod::Win32Cloak,
                });
            }
        }
        diff
    }

    pub(super) fn emit_enable_off_unhide_plan(&mut self) {
        self.tx_gen = self.tx_gen.saturating_add(1);
        let tx_gen = self.tx_gen;
        let mut show_and_move = Vec::new();
        let handles: Vec<PlatformWindowHandle> = self.hidden_handles.iter().copied().collect();
        for handle in handles {
            let restore_rect = self
                .world
                .window_by_handle(handle)
                .map_or(Rect::new(0, 0, 800, 600), |wk| {
                    self.world.windows()[wk].last_restore_rect
                });
            let is_floating = self.world.window_by_handle(handle).is_some_and(|wk| {
                matches!(
                    self.world.windows()[wk].placement(),
                    WindowPlacement::Floating { .. }
                )
            });
            self.hidden_handles.remove(&handle);
            self.geometry_fsm.remove_handle(handle);
            self.last_dispatched_rects.remove(&handle);
            self.last_dispatched_floating.remove(&handle);
            show_and_move.push(WindowShowMoveOp {
                handle,
                tx_gen,
                topology_epoch: self.topology_epoch,
                unhide: true,
                target_rect: restore_rect,
                is_floating,
                cross_dpi_move: false,
            });
        }
        if show_and_move.is_empty() {
            self.wal_seq = self.wal_seq.saturating_add(1);
            let monitors = self.wal_monitor_entries();
            self.coordinator
                .prune_all_hidden(self.wal_seq, monitors, self.now.0 / 1_000);
        } else {
            let plan_id = self.plan_id.saturating_add(1);
            self.wal_seq = self.wal_seq.saturating_add(1);
            let plan = DesiredLayoutPlan {
                plan_id,
                wal_seq: self.wal_seq,
                topology_epoch: self.topology_epoch,
                show_and_move,
                hides: Vec::new(),
                recovery_entries: Vec::new(),
                focus: None,
                warp_pointer: None,
                suppress_focus_from_hiding: SmallVec::new(),
            };
            self.dispatch_built_plan(plan);
        }
    }

    fn dispatch_built_plan(&mut self, plan: DesiredLayoutPlan) {
        self.plan_id = plan.plan_id;
        self.coordinator.mark_latest_plan_id(plan.plan_id);
        for op in &plan.show_and_move {
            self.handle_last_plan_id.insert(op.handle, plan.plan_id);
        }
        if !plan.hides.is_empty() {
            let handles: Vec<PlatformWindowHandle> = plan.hides.iter().map(|h| h.handle).collect();
            for &h in &handles {
                self.handle_last_plan_id.insert(h, plan.plan_id);
            }
            self.plan_hidden_handles.insert(plan.plan_id, handles);
            while self.plan_hidden_handles.len() > 64 {
                if let Some(&oldest) = self.plan_hidden_handles.keys().next() {
                    let _ = self.plan_hidden_handles.remove(&oldest);
                }
            }
        }
        let monitors = self.wal_monitor_entries();
        let now_ms = self.now.0 / 1_000;
        if self.sync_plan_execution {
            let outcomes = self.coordinator.execute_plan_sync(plan, monitors, now_ms);
            for outcome in outcomes {
                self.lane1_os_queue.push_back(PlatformEvent::ApplyOutcome {
                    outcome,
                    at: self.now,
                });
            }
        } else {
            self.pending_async_plans.push_back(DispatchedPlanPacket {
                plan,
                monitors,
                now_ms,
                after_plan_native_states: Vec::new(),
            });
        }
    }

    pub(super) fn wal_monitor_entries(&self) -> Vec<WalMonitorEntry> {
        self.world
            .monitor_order()
            .iter()
            .map(|&mk| {
                let info = &self.world.monitors()[mk].info;
                WalMonitorEntry {
                    display_id: info.id.clone(),
                    visible_rect: info.work_area,
                }
            })
            .collect()
    }

    pub(super) fn publish_state_diff_events(&mut self) {
        let gf = self.world.global_focus();
        let cur_ws = self.world.workspaces()[gf.workspace].name.clone();
        let cur_wid = gf.window.map(|wk| self.world.windows()[wk].id);
        let cur_mk = self.world.workspaces()[gf.workspace].monitor();
        let cur_mon_id = self.world.monitors()[cur_mk].info.id.clone();
        let cur_mon_name = self.world.monitors()[cur_mk].info.name.clone();

        if gf.window != self.last_known_focused_window {
            if self.last_known_focused_window.is_some() {
                self.prev_focused_window = self.last_known_focused_window;
            }
            self.last_known_focused_window = gf.window;
        }
        if cur_ws != self.last_pub_workspace {
            let prev = std::mem::replace(&mut self.last_pub_workspace, cur_ws.clone());
            self.hub.publish(&ServerEvent::FocusedWorkspaceChanged {
                workspace: cur_ws.as_str().to_owned(),
                prev_workspace: prev.as_str().to_owned(),
            });
            if self.enabled && !self.read_only_daemon {
                if let Some((program, args)) = self.config.exec_on_workspace_change.split_first() {
                    if !program.is_empty() {
                        let mut env = self.config.exec.resolved_env.clone();
                        env.insert(
                            "AEROSPACE_FOCUSED_WORKSPACE".to_owned(),
                            cur_ws.as_str().to_owned(),
                        );
                        env.insert(
                            "AEROSPACE_PREV_WORKSPACE".to_owned(),
                            prev.as_str().to_owned(),
                        );
                        self.enqueue_exec_job(PendingExecJob::DirectArgv {
                            program: program.clone(),
                            args: args.to_vec(),
                            env,
                        });
                    }
                }
            }
        }
        if cur_mon_id != self.last_pub_monitor_id {
            self.last_pub_monitor_id.clone_from(&cur_mon_id);
            self.hub.publish(&ServerEvent::FocusedMonitorChanged {
                monitor_id: cur_mon_id,
                monitor_name: cur_mon_name,
            });
        }
        if cur_wid != self.last_pub_focus_window {
            self.last_pub_focus_window = cur_wid;
            self.hub.publish(&ServerEvent::FocusChanged {
                window_id: cur_wid.map(|w| w.0),
                workspace: cur_ws.as_str().to_owned(),
            });
        }
    }

    fn tolerance_for_handle(&self, handle: Option<PlatformWindowHandle>) -> i32 {
        let mk = handle
            .and_then(|h| self.world.window_by_handle(h))
            .and_then(|wk| self.world.window_workspace(wk))
            .map(|ws| self.world.workspaces()[ws].monitor())
            .or_else(|| self.world.primary_monitor_key());
        let Some(mk) = mk else {
            return 2;
        };
        let mon = &self.world.monitors()[mk].info;
        geometry_tolerance_px(mon.coord_space, mon.scale_factor, 0)
    }

    fn run_pure_read_bypass(&self, cmd: &CmdArgs, read_only: bool) -> ServerAnswer {
        if matches!(cmd, CmdArgs::False) {
            return ServerAnswer {
                exit_code: ExitCode::False.as_i32(),
                stdout: String::new(),
                stderr: String::new(),
                server_version_and_hash: self.server_version_and_hash.clone(),
                data: None,
            };
        }
        match self.execute_pure_read_cmd(cmd, read_only) {
            Ok(stdout) => ServerAnswer::ok(stdout, &self.server_version_and_hash),
            Err(stderr) => ServerAnswer::fail(stderr, &self.server_version_and_hash),
        }
    }
}

const fn is_pure_cached_read_cmd(cmd: &CmdArgs) -> bool {
    matches!(
        cmd,
        CmdArgs::ListWindows { .. }
            | CmdArgs::ListWorkspaces { .. }
            | CmdArgs::ListMonitors { .. }
            | CmdArgs::ListApps { .. }
            | CmdArgs::ListModes { .. }
            | CmdArgs::Config { .. }
            | CmdArgs::True
            | CmdArgs::False
    )
}

const fn hide_method_for_profile(profile: TargetProfile) -> HideMethod {
    match profile {
        TargetProfile::MacOs => HideMethod::CornerPark,
        TargetProfile::LinuxX11 => HideMethod::X11Unmap,
        TargetProfile::LinuxGnome | TargetProfile::LinuxKde => HideMethod::WaylandMinimize,
        TargetProfile::Windows => HideMethod::Win32Cloak,
    }
}

const fn outcome_handle(outcome: &ApplyOutcome) -> Option<PlatformWindowHandle> {
    match outcome {
        ApplyOutcome::Applied { handle, .. }
        | ApplyOutcome::Clamped { handle, .. }
        | ApplyOutcome::Hidden { handle, .. }
        | ApplyOutcome::DroppedStaleEpoch { handle, .. }
        | ApplyOutcome::WindowGone { handle, .. }
        | ApplyOutcome::AccessDenied { handle, .. } => Some(*handle),
        ApplyOutcome::HandleRemapped { new_handle, .. } => Some(*new_handle),
        ApplyOutcome::FocusApplied { .. } | ApplyOutcome::WalFailed { .. } => None,
    }
}

const fn restore_kind_for(placement: WindowPlacement) -> RestorePlacement {
    match placement {
        WindowPlacement::Floating { .. } => RestorePlacement::Floating,
        WindowPlacement::Tiling { .. } => RestorePlacement::Tiling,
        WindowPlacement::NativeFullscreen { restore_to, .. }
        | WindowPlacement::NativeMinimized { restore_to }
        | WindowPlacement::NativeHiddenApp { restore_to, .. } => restore_to,
        WindowPlacement::Popup => RestorePlacement::Reclassify,
    }
}

fn restored_placement_for(world: &WorldState, wk: WindowKey, ws: WorkspaceKey) -> WindowPlacement {
    let restore = match world.windows()[wk].placement() {
        WindowPlacement::NativeFullscreen { restore_to, .. }
        | WindowPlacement::NativeMinimized { restore_to }
        | WindowPlacement::NativeHiddenApp { restore_to, .. } => restore_to,
        other => return other,
    };
    match restore {
        RestorePlacement::Floating => WindowPlacement::Floating { workspace: ws },
        RestorePlacement::Tiling | RestorePlacement::Reclassify => WindowPlacement::Tiling {
            parent: world.workspaces()[ws].root_tiling(),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameStepControl {
    Continue,
    Abort,
    Suspended,
}

#[derive(Default)]
struct LayoutDiffBatch {
    show_and_move: Vec<WindowShowMoveOp>,
    hides: Vec<WindowHideOp>,
    recovery_entries: Vec<RecoveryEntry>,
    suppress_focus_from_hiding: SmallVec<[PlatformWindowHandle; 8]>,
}

fn push_list_frames(
    frames: &mut Vec<ShellFrame>,
    items: Vec<Shell<CmdArgs>>,
    depth: usize,
    make_rest: impl FnOnce(VecDeque<Shell<CmdArgs>>, usize) -> ShellFrame,
) {
    let mut rem: VecDeque<_> = items.into_iter().collect();
    if let Some(first) = rem.pop_front() {
        if !rem.is_empty() {
            frames.push(make_rest(rem, depth));
        }
        frames.push(ShellFrame::ExecShell {
            shell: first,
            depth,
        });
    }
}

fn record_cmd_output(tx: &mut ActiveTransaction, exit_code: i32, stdout: &str, stderr: &str) {
    tx.last_exit_code = exit_code;
    if stdout.is_empty() {
        tx.last_stdout.clear();
    } else {
        stdout.clone_into(&mut tx.last_stdout);
        if tx.pipe_capture_depth > 0 {
            append_line(&mut tx.pipe_stage_stdout, stdout);
        } else {
            append_line(&mut tx.stdout_acc, stdout);
        }
    }
    if !stderr.is_empty() {
        append_line(&mut tx.stderr_acc, stderr);
    }
}

fn log_unmatched_rpc_result(result: &Result<RpcPayload, PlatformError>) {
    if let Ok(RpcPayload::BindingsApplied { mode, warnings }) = result {
        for warning in warnings {
            eprintln!("WARN: hotkey binding warning (mode '{mode}'): {warning}");
        }
    }
}

fn append_line(buf: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    if !buf.is_empty() && !buf.ends_with('\n') {
        buf.push('\n');
    }
    buf.push_str(text);
}
