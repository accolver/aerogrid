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
mod inline;
#[cfg(test)]
mod inline_tests;
pub mod runtime;

pub use inline::InlineRuleProfiles;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aero_classify::WindowDecision;
use aero_cli_args::{
    CmdArgs, ExitCode, LogicalWorkspaceName, ParsedCmd, ServerEventType, Shell, parse_cmd_args,
};
use aero_config::{SynthesizedConfig, TargetProfile, WindowLaunchLayout};
use aero_core::{
    DragResizeSnapshot, DragSide, Manageability, MruPolicy, NewWindowSpec, Orientation,
    RestorePlacement, TilingChild, TitleHydrationState, UnmanageableReason, WindowId, WindowKey,
    WindowPlacement, WorkspaceKey, WorldState,
};
use aero_ipc::subscribe::SubscriberHub;
use aero_ipc::{ClientRequest, ServerAnswer, ServerEvent};
use aero_platform::backend::WalFailure;
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, DesiredLayoutPlan, FocusOp, HideMethod,
    MonitorInfo, NativeWindowStateOp, PlatformBackend, PlatformError, PlatformEvent,
    PlatformWindowHandle, Point, PointerHit, RecoveryEntry, Rect, RestoreSummary, RpcPayload,
    RuntimeBackendConfig, SimInstant, TrayAction, TrayMenuState, WindowCreationInfo, WindowHideOp,
    WindowShowMoveOp, WorkspaceDesktopSnapshot,
};
use smallvec::SmallVec;

use crate::config_discovery::LoadedConfigSource;
use crate::coordinator::PlanCoordinator;
use crate::echo::{
    FocusEchoFsm, GeometryEchoFsm, GeometryObservationAction, GeometryOutcomeAction,
    SetFrameRequest, geometry_tolerance_px,
};
use crate::exec::{MAX_PENDING_EXEC_JOBS, PendingExecJob};
use crate::loaded::Store;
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

/// Click-intent grace window after `LeftMouseDown` so fast trackpad taps (`< 250 ms`) are not
/// wrongly absorbed by `FocusEchoFsm` while keeping `suppress_from_hiding` intact (`H4`).
pub const CLICK_INTENT_GRACE_US: u64 = 250_000;
/// Upper bound on queued Lane-2 transactions accepted from external EWMH pager/client messages
/// (`AGENTS.md §5.2`, `v0.4.0 M1`).
const MAX_EXTERNAL_LANE2_QUEUE: usize = 256;
const MAX_X11_RETIREMENT_RETRIES: usize = 1024;

/// Off-Brain async WAL handle-remap request serialized under `PlanCoordinator::stage_lock` (`C5`).
#[derive(Debug, Clone)]
pub struct PendingWalRemap {
    pub watermark_plan_id: u64,
    pub old_handle: PlatformWindowHandle,
    pub new_handle: PlatformWindowHandle,
    pub wal_seq: u64,
    pub monitors: Vec<WalMonitorEntry>,
    pub now_ms: u64,
}

/// Strictly FIFO coordinator operation emitted by the Brain in async mode (`H2`, `M1`).
#[derive(Debug, Clone)]
pub enum PendingCoordinatorOp {
    ConfirmDestroy(crate::coordinator::RetirementReceipt),
    RetireX11(crate::coordinator::RetirementReceipt, Arc<AtomicBool>),
    QueryGnomePointer {
        epoch: u64,
        plan_id: u64,
        flushed: bool,
        token: CommandToken,
    },
    ConfirmShow(crate::coordinator::ShowReceipt),
    ExecutePlan(Box<DispatchedPlanPacket>),
    RemapHandle(PendingWalRemap),
    SetNativeWindowState {
        lifetime: Option<[u32; 4]>,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    },
    PruneAllHidden {
        retain_gnome: Option<BTreeSet<PlatformWindowHandle>>,
        wal_seq: u64,
        monitors: Vec<WalMonitorEntry>,
        now_ms: u64,
    },
}

/// One possible release-only AX move. Never infer a move from pointer travel alone.
#[derive(Clone, Copy)]
struct MacMove {
    window: WindowKey,
    handle: PlatformWindowHandle,
    generation: u64,
    start: Rect,
    press: Point,
    alt: bool,
    release: Option<(Point, SimInstant)>,
    // Keep the original wait bound even when a newer frame replaces the drop geometry.
    first_frame_at: Option<SimInstant>,
    frame: Option<(Rect, SimInstant)>,
}

/// Pre-drag state captured on `EnterUserDrag` / `UserDragStarted` (`C1`, `C2`, `H1`).
#[derive(Debug, Clone)]
pub(super) struct ActiveUserDrag {
    pub handle: PlatformWindowHandle,
    pub native_start: Option<SimInstant>,
    pub alt_move: bool,
    pub start_rect: Rect,
    pub last_observed_rect: Rect,
    pub h_snaps: Vec<DragResizeSnapshot>,
    pub v_snaps: Vec<DragResizeSnapshot>,
    pub skip_resize: bool,
}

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

#[derive(Debug, Clone)]
pub(crate) struct GnomeShowGuard {
    pub pid: u32,
    pub start: u64,
    pub move_required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct GnomePointerOrigin {
    epoch: u64,
    plan_id: u64,
    topology: u64,
    generation: u64,
}

/// Outbound plan queued for async Tokio `PlanCoordinator::execute_packet_async`.
#[derive(Debug, Clone)]
pub struct DispatchedPlanPacket {
    pub(crate) mac_shows: BTreeMap<PlatformWindowHandle, Arc<AtomicBool>>,
    #[cfg(target_os = "linux")]
    pub(crate) kwin_trace_epoch: u64,
    pub(crate) x11_retry: bool,
    pub(crate) gnome_epoch: Option<u64>,
    /// Distinguish pre-Hello GNOME from backends without stream epochs.
    pub(crate) requires_gnome_hello: bool,
    pub(crate) restore_only: bool,
    pub(crate) gnome_shows: BTreeMap<PlatformWindowHandle, GnomeShowGuard>,
    pub(crate) loaded_dispatch: Option<Arc<crate::loaded::DispatchSlot>>,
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
    InternalActivate(WindowId, Option<[u32; 4]>),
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
    CloseBatch {
        remaining: BTreeMap<CommandToken, WindowKey>,
        any_failed: bool,
    },
    DebugWindow {
        handle: PlatformWindowHandle,
    },
    Volume,
    QueryPointerForMoveMouse {
        target: aero_cli_args::MouseTarget,
        fail_if_noop: bool,
        gnome_origin: Option<GnomePointerOrigin>,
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
    SetAnchorWindow(Option<WindowId>),
    RestorePipeInput {
        prev_pipe_input: String,
    },
    RestoreHookResult {
        saved_exit_code: i32,
        saved_last_stdout: String,
        saved_pipe_input: String,
    },
    ActivateWindow {
        window_id: WindowId,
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
        preserve_stdin: bool,
        increment_depth: bool,
    },
    PushAnchoredShells {
        items: Vec<(WindowId, Shell<CmdArgs>)>,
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
    pub hotkey_at: Option<SimInstant>,
    pub hotkey_epoch: crate::loaded::HotkeyEpoch,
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
        let initial_frame = match queued.origin {
            TransactionOrigin::InternalActivate(window_id, _) => {
                ShellFrame::ActivateWindow { window_id }
            }
            _ => ShellFrame::ExecShell {
                shell: queued.shell,
                depth: 0,
            },
        };
        Self {
            origin: queued.origin,
            frames: vec![initial_frame],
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

/// Fire-and-forget background RPC classification so error handling never misattributes a
/// hotkey/mode binding error as a `start-at-login` warning and can safely recover failed modal
/// binding installs back to `"main"` (`TDD.md §8.3`, `R2-H4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BgRpcKind {
    LoginItem,
    SetBindings {
        mode: String,
        fallback_to_main: bool,
    },
}

#[derive(Default)]
struct X11Handoffs {
    interrupted_hides: bool,
    activations: BTreeMap<WindowId, [u32; 4]>,
    deferred: BTreeSet<WindowId>,
    retirements: VecDeque<X11Retirement>,
    outstanding: BTreeMap<PlatformWindowHandle, usize>,
    blocked_hides: BTreeMap<PlatformWindowHandle, [u32; 4]>,
}

struct X11Retirement {
    handle: PlatformWindowHandle,
    previous: [u32; 4],
    pid: u32,
    start: u64,
    done: Arc<AtomicBool>,
    deadline: SimInstant,
    retries: u8,
}

#[derive(Debug, Clone, Copy)]
enum StorageRetry {
    Scheduled(SimInstant),
    Dispatched,
    TimeoutScheduled(SimInstant),
    FinalDispatched,
    Exhausted,
}

impl StorageRetry {
    fn failed(previous: Option<&Self>, now: SimInstant, kind: WalFailure) -> Self {
        match previous {
            None => Self::Scheduled(now.plus_millis(100)),
            Some(Self::Dispatched) if kind == WalFailure::Deadline => {
                Self::TimeoutScheduled(now.plus_millis(500))
            }
            _ => Self::Exhausted,
        }
    }

    fn deadline(self) -> Option<SimInstant> {
        match self {
            Self::Scheduled(at) | Self::TimeoutScheduled(at) => Some(at),
            _ => None,
        }
    }

    fn dispatched(&mut self) {
        *self = match *self {
            Self::Scheduled(_) => Self::Dispatched,
            Self::TimeoutScheduled(_) => Self::FinalDispatched,
            other => other,
        };
    }
}

/// Exactly one of Stage A and a successor solve can claim an unstarted restore.
struct QueuedMacShow {
    claimed: Arc<AtomicBool>,
    park: MacPark,
}

#[derive(Clone, Copy)]
struct GeometrySample {
    rect: Rect,
    down: bool,
    at: SimInstant,
    generation: u64,
    before_mac_show: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MacHideState {
    InFlight,
    // Superseded by a show that has not reached Stage A. The hide may
    // still be needed, but its old generation cannot settle it.
    Interrupted,
    Settled,
}

struct MacPark {
    transfer_deadline: SimInstant,
    held: bool,
    op: WindowHideOp,
    state: MacHideState,
    shrank: bool,
}

impl MacPark {
    fn awaits_result(&self, tx_gen: u64, epoch: u64) -> bool {
        self.state == MacHideState::InFlight
            && self.op.tx_gen == tx_gen
            && self.op.topology_epoch == epoch
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingGnomeHide {
    InFlight(u64),
    Interrupted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GnomeRestore {
    Owned,
    AwaitHidden,
    Uncertain,
}

#[derive(Default)]
struct GnomeHideRetries {
    pointer_generation: u64,
    epoch: Option<u64>,
    /// Preserve lifetime-checked responsibility even when an enabled refresh
    /// is immediately superseded by disable before its layout can run.
    obligations: BTreeMap<PlatformWindowHandle, GnomeRestore>,
    refresh_deadline: Option<SimInstant>,
    /// Independent of storage failures: even a spent retry can be superseded
    /// before Stage B. Only an interrupted packet needs a standalone solve.
    pending: BTreeMap<PlatformWindowHandle, PendingGnomeHide>,
    /// One normal retry per intent and a delayed final try only on missed WAL ACK.
    deadlines: BTreeMap<PlatformWindowHandle, StorageRetry>,
    /// Geometry settlement alone cannot prove an unhide ran.
    restore: BTreeMap<PlatformWindowHandle, u64>,
    /// A lifecycle fence also cancels Stage A of an unstarted mixed packet.
    resume_shows: bool,
    /// Reconnect can thaw the model before the session actually unlocks.
    locked: bool,
}

/// Exact O(1) composition of clamped gap transforms `x -> clamp(x + delta, lo, hi)` on
/// pre-clamped inputs `x in [0, MAX_RUNTIME_GAP_PX]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AxisGapPlan {
    active: bool,
    lo: i32,
    hi: i32,
    delta: i32,
}

impl Default for AxisGapPlan {
    fn default() -> Self {
        Self {
            active: false,
            lo: 0,
            hi: aero_core::MAX_RUNTIME_GAP_PX,
            delta: 0,
        }
    }
}

impl AxisGapPlan {
    fn apply(self, config_val: i32) -> i32 {
        if !self.active {
            return config_val;
        }
        let max_i64 = i64::from(aero_core::MAX_RUNTIME_GAP_PX);
        let base = i64::from(config_val).clamp(0, max_i64);
        let out = (base + i64::from(self.delta)).clamp(i64::from(self.lo), i64::from(self.hi));
        i32::try_from(out).unwrap_or(0)
    }

    fn apply_if_active(self, slot: &mut i32) {
        if self.active {
            *slot = self.apply(*slot);
        }
    }

    fn record(&mut self, mode: aero_core::ResizeMode) {
        let max_i64 = i64::from(aero_core::MAX_RUNTIME_GAP_PX);
        self.active = true;
        let signed: i64 = match mode {
            aero_core::ResizeMode::Set(v) => {
                let c = v.clamp(0, aero_core::MAX_RUNTIME_GAP_PX);
                self.lo = c;
                self.hi = c;
                self.delta = 0;
                return;
            }
            aero_core::ResizeMode::Add(d) => i64::from(d),
            aero_core::ResizeMode::Sub(d) => -i64::from(d),
        };
        let new_lo = (i64::from(self.lo) + signed).clamp(0, max_i64);
        let new_hi = (i64::from(self.hi) + signed).clamp(0, max_i64);
        let new_delta = i64::from(self.delta) + signed;
        if new_lo == new_hi || new_delta <= new_lo - max_i64 {
            self.lo = i32::try_from(new_lo).unwrap_or(0);
            self.hi = self.lo;
            self.delta = 0;
        } else if new_delta >= new_hi {
            self.lo = i32::try_from(new_hi).unwrap_or(aero_core::MAX_RUNTIME_GAP_PX);
            self.hi = self.lo;
            self.delta = 0;
        } else {
            self.lo = i32::try_from(new_lo).unwrap_or(0);
            self.hi = i32::try_from(new_hi).unwrap_or(aero_core::MAX_RUNTIME_GAP_PX);
            self.delta = i32::try_from(new_delta).unwrap_or(0);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RuntimeGaps {
    pub(super) inner_horizontal: AxisGapPlan,
    pub(super) inner_vertical: AxisGapPlan,
    pub(super) outer_left: AxisGapPlan,
    pub(super) outer_right: AxisGapPlan,
    pub(super) outer_top: AxisGapPlan,
    pub(super) outer_bottom: AxisGapPlan,
}

impl RuntimeGaps {
    pub(super) const fn is_empty(self) -> bool {
        !self.inner_horizontal.active
            && !self.inner_vertical.active
            && !self.outer_left.active
            && !self.outer_right.active
            && !self.outer_top.active
            && !self.outer_bottom.active
    }

    fn apply_gap_config(self, g: &mut aero_core::GapConfig) {
        self.inner_horizontal
            .apply_if_active(&mut g.inner_horizontal);
        self.inner_vertical.apply_if_active(&mut g.inner_vertical);
        self.outer_left.apply_if_active(&mut g.outer_left);
        self.outer_right.apply_if_active(&mut g.outer_right);
        self.outer_top.apply_if_active(&mut g.outer_top);
        self.outer_bottom.apply_if_active(&mut g.outer_bottom);
    }

    pub(super) fn apply_to(self, settings: &mut aero_core::CoreSettings) {
        if self.is_empty() {
            return;
        }
        if settings.monitor_gaps.is_empty() {
            self.apply_gap_config(&mut settings.gaps);
        } else {
            for g in &mut settings.monitor_gaps {
                self.apply_gap_config(g);
            }
        }
    }

    pub(super) fn record(&mut self, target: aero_core::GapsTarget, mode: aero_core::ResizeMode) {
        if target.includes_inner_horizontal() {
            self.inner_horizontal.record(mode);
        }
        if target.includes_inner_vertical() {
            self.inner_vertical.record(mode);
        }
        if target.includes_outer() {
            self.outer_left.record(mode);
            self.outer_right.record(mode);
            self.outer_top.record(mode);
            self.outer_bottom.record(mode);
        }
    }
}

struct InitialWindowTarget {
    workspace: WorkspaceKey,
    floating: bool,
    routed: bool,
    eligible: bool,
}

/// Core 2-Lane Brain Actor (`TDD.md §6.2–§6.4`).
#[allow(clippy::struct_excessive_bools)]
pub struct DaemonBrain {
    loaded: Option<Box<crate::loaded::Actor>>,
    pub(super) world: WorldState,
    pub(super) profile: TargetProfile,
    pub(super) config: SynthesizedConfig,
    pub(super) runtime_gaps: RuntimeGaps,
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
    pub(super) hotkeys_suspended: bool,
    pub(super) during_startup: bool,
    // Independent of the callback matcher and whether after-startup-command is configured.
    launch_placement_ready: bool,
    // Closing the last window is not process termination (notably on macOS).
    // Keep one start time per observed PID, independently of config reloads.
    observed_processes: BTreeMap<u32, u64>,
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
    /// Invalidate only on independent intent, never on a sibling's retry.
    unobserved_moves: BTreeSet<PlatformWindowHandle>,
    /// Latest `KWin` show/hide, retained through silent expiry and monitor refresh.
    kwin_generation: BTreeMap<PlatformWindowHandle, u64>,
    pub(super) last_dispatched_floating: BTreeMap<PlatformWindowHandle, bool>,
    pub(super) last_dispatched_focus: Option<PlatformWindowHandle>,
    pub(super) last_observed_native_focus: Option<PlatformWindowHandle>,
    pub(super) prev_live_focus: Option<(LogicalWorkspaceName, Option<WindowId>)>,
    pub(super) last_known_live_focus: (LogicalWorkspaceName, Option<WindowId>),
    pub(super) last_pointer_pos: Option<Point>,
    pub(super) pending_warp_pointer: Option<Point>,
    pub(super) next_window_layout_override: Option<aero_cli_args::LayoutDescription>,

    /// Handles marked `Unmanageable` (e.g. Win32 UIPI `AccessDenied`), surfaced in `debug-windows`.
    pub(super) unmanageable_handles: BTreeMap<PlatformWindowHandle, UnmanageableReason>,
    /// Per-PID exponential backoff (`1s -> 2s -> 5s`) on hung-app RPC timeouts (never GCs windows!).
    pub(super) hung_app_backoff: BTreeMap<u32, (u32, SimInstant)>,
    /// Active WAL failure warning raised when Stage B hides were aborted fail-safe.
    pub(super) wal_warning_active: Option<String>,
    /// Active `start-at-login` (`SMAppService`) warning surfaced in tray / CLI (`H4`).
    pub(super) login_item_warning: Option<String>,
    /// Last synced `start-at-login` setting (prevents redundant `SMAppService` calls on reload).
    pub(super) start_at_login_synced: Option<bool>,
    /// Fire-and-forget background RPC tokens (`start-at-login`, urgent mode escape, reload rebind)
    /// that never suspend Lane 2 (`H8`, `R2-H4`).
    pub(super) pending_bg_rpc_tokens: BTreeMap<CommandToken, BgRpcKind>,
    /// Most recent `set_active_bindings_async` token issued (foreground or background) so late
    /// errors from superseded binding calls cannot eject the user from a newer mode (`R2-M1`).
    pub(super) latest_bindings_token: Option<CommandToken>,
    /// Handles known to run under `XWayland` inside a Wayland compositor (widens logical-coord
    /// tolerance by `+ceil(max_monitor_scale)`, `TDD.md §6.3 B`).
    pub(super) xwayland_handles: BTreeSet<PlatformWindowHandle>,
    /// Pre-drag snapshot held while a window is in `GeometryState::UserManipulating` (`C1`, `H1`).
    pub(super) active_user_drag: Option<ActiveUserDrag>,
    /// Live left mouse button state tracked via `LeftMouseDown`/`LeftMouseUp` (`H4`).
    pub(super) left_mouse_down: bool,
    /// Monotonic timestamp of most recent `LeftMouseDown` for fast-click grace (`H4`).
    pub(super) last_left_mouse_down_at: Option<SimInstant>,
    option_press: Option<Point>,
    mac_move: Option<MacMove>,
    last_native_drag_end: Option<SimInstant>,
    /// Monotonic timestamp of most recent `LeftMouseUp` to mask late `bg_geometry` samples (`H1`).
    pub(super) last_left_mouse_up_at: Option<SimInstant>,
    /// Last tray menu snapshot pushed to backend (dirty-diff avoids redundant main-thread updates, `M3`).
    pub(super) last_tray_state: Option<TrayMenuState>,
    pub(super) settings_editor: Option<crate::desktop::Editor>,
    inline: inline::InlineEditor,
    pub(super) settings_window_handle: Option<PlatformWindowHandle>,
    /// Last EWMH desktop/workarea snapshot pushed to Linux X11 backend (dirty-diff avoids redundant
    /// root/window property churn, `H1`, `M4`).
    pub(super) last_ewmh_desktops: Option<WorkspaceDesktopSnapshot>,
    /// Windows hidden by a specific plan so `ApplyOutcome::WalFailed` rolls back `hidden_handles`.
    pub(super) plan_hidden_handles: BTreeMap<u64, Vec<PlatformWindowHandle>>,
    /// Latest X11 hide generation and whether an earlier attempt might have run.
    pending_x11_hides: BTreeMap<PlatformWindowHandle, (u64, bool)>,
    x11_lifetimes: BTreeMap<PlatformWindowHandle, [u32; 4]>,
    x11_handoffs: X11Handoffs,
    x11_wal_retries: BTreeMap<PlatformWindowHandle, StorageRetry>,
    /// Independent `KWin` budget for each continuous hide intent.
    kwin_wal_retries: BTreeMap<PlatformWindowHandle, StorageRetry>,
    last_x11_wal_failure: Option<(u64, u64, WalFailure)>,
    pending_native_shows: BTreeMap<PlatformWindowHandle, (u64, u64)>,
    gnome_retries: GnomeHideRetries,
    /// Latest `plan_id` that touched each handle (gates `WalFailed` rollback against supersession).
    pub(super) handle_last_plan_id: BTreeMap<PlatformWindowHandle, u64>,
    experimental_minimize: bool,
    mac_parks: BTreeMap<PlatformWindowHandle, MacPark>,
    queued_mac_shows: BTreeMap<PlatformWindowHandle, QueuedMacShow>,
    mac_geometry_generation: BTreeMap<PlatformWindowHandle, (u64, u64)>,
    mac_lifetimes: BTreeMap<PlatformWindowHandle, aero_platform::backend::OneShotPermit>,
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
    bg_geometry: BTreeMap<PlatformWindowHandle, GeometrySample>,
    pub(super) bg_pointer_moved: Option<(Point, PointerHit, SimInstant)>,
    pub(super) bg_titles: BTreeMap<PlatformWindowHandle, (String, SimInstant)>,
    pub(super) bg_full_refresh_epoch: Option<u64>,

    pub(super) completed_ipc: VecDeque<CompletedIpcReply>,
    pub(super) pending_coordinator_ops: VecDeque<PendingCoordinatorOp>,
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
    fn initial_focus(world: &WorldState) -> (LogicalWorkspaceName, String) {
        let focused = &world.workspaces()[world.global_focus().workspace];
        let monitor = &world.monitors()[focused.monitor()].info;
        (focused.name.clone(), monitor.id.clone())
    }

    #[must_use]
    pub fn new(
        cfg: BrainConfig,
        backend: Arc<dyn PlatformBackend>,
        coordinator: Arc<PlanCoordinator>,
        hub: Arc<SubscriberHub>,
        now: SimInstant,
    ) -> Self {
        let mut brain = Self::initial_state(cfg, backend, coordinator, hub, now);
        brain.sync_runtime_backend_config();
        brain.sync_tray_state();
        brain.sync_ewmh_desktops();
        brain
    }

    #[allow(clippy::too_many_lines)]
    fn initial_state(
        cfg: BrainConfig,
        backend: Arc<dyn PlatformBackend>,
        coordinator: Arc<PlanCoordinator>,
        hub: Arc<SubscriberHub>,
        now: SimInstant,
    ) -> Self {
        let core_settings = build_core_settings(&cfg.config, &cfg.monitors);
        let world = WorldState::new(cfg.monitors, core_settings);
        let (initial_ws, initial_mon) = Self::initial_focus(&world);

        Self {
            loaded: coordinator.loaded.as_ref().and_then(Store::actor),
            world,
            profile: cfg.profile,
            active_mode: Self::initial_mode(&cfg.config),
            config: cfg.config,
            runtime_gaps: RuntimeGaps::default(),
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
            enabled: true,
            hotkeys_suspended: false,
            during_startup: false,
            launch_placement_ready: false,
            observed_processes: BTreeMap::new(),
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
            unobserved_moves: BTreeSet::new(),
            kwin_generation: BTreeMap::new(),
            last_dispatched_floating: BTreeMap::new(),
            last_dispatched_focus: None,
            last_observed_native_focus: None,
            prev_live_focus: None,
            last_known_live_focus: (initial_ws.clone(), None),
            last_pointer_pos: None,
            pending_warp_pointer: None,
            next_window_layout_override: None,
            unmanageable_handles: BTreeMap::new(),
            hung_app_backoff: BTreeMap::new(),
            wal_warning_active: None,
            login_item_warning: None,
            start_at_login_synced: None,
            pending_bg_rpc_tokens: BTreeMap::new(),
            latest_bindings_token: None,
            xwayland_handles: BTreeSet::new(),
            active_user_drag: None,
            left_mouse_down: false,
            last_left_mouse_down_at: None,
            option_press: None,
            mac_move: None,
            last_native_drag_end: None,
            last_left_mouse_up_at: None,
            last_tray_state: None,
            settings_editor: None,
            inline: inline::InlineEditor::new(cfg.initial_config_hash),
            settings_window_handle: None,
            last_ewmh_desktops: None,
            plan_hidden_handles: BTreeMap::new(),
            pending_x11_hides: BTreeMap::new(),
            x11_lifetimes: BTreeMap::new(),
            x11_handoffs: X11Handoffs::default(),
            x11_wal_retries: BTreeMap::new(),
            kwin_wal_retries: BTreeMap::new(),
            last_x11_wal_failure: None,
            pending_native_shows: BTreeMap::new(),
            gnome_retries: GnomeHideRetries::default(),
            handle_last_plan_id: BTreeMap::new(),
            experimental_minimize: false,
            mac_parks: BTreeMap::new(),
            queued_mac_shows: BTreeMap::new(),
            mac_geometry_generation: BTreeMap::new(),
            mac_lifetimes: BTreeMap::new(),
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
            bg_pointer_moved: None,
            bg_titles: BTreeMap::new(),
            bg_full_refresh_epoch: None,
            completed_ipc: VecDeque::new(),
            pending_coordinator_ops: VecDeque::new(),
            pending_async_reloads: VecDeque::new(),
            pending_exec_jobs: VecDeque::new(),
            after_startup_dispatched: false,
            sync_plan_execution: cfg.sync_plan_execution,
            now,
        }
    }

    pub(crate) fn handoff_loaded(&mut self) {
        if let Some(probe) = self.loaded.take() {
            probe.handoff();
        }
    }

    fn initial_mode(config: &SynthesizedConfig) -> Option<String> {
        if config.modes.contains_key("main") {
            Some("main".to_owned())
        } else {
            config.modes.keys().next().cloned()
        }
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

    /// True iff ANY Brain deadline timer is armed (RPC, inline edit, Focus FSM, Geometry FSM, `PendingTransition`,
    /// or post-unlock tombstone settle grace) so `run_actor_loop` sweeps them reliably (`TDD.md §6.3`).
    #[must_use]
    pub fn has_pending_deadlines(&self) -> bool {
        self.mac_move.is_some_and(|m| m.frame.is_some())
            || self.inline.busy()
            || self.active_tx.is_some()
            || !self.x11_handoffs.retirements.is_empty()
            || self.focus_fsm.expectation().is_some()
            || (self.experimental_minimize && self.mac_parks.values().any(|p| p.held))
            || self.geometry_fsm.has_active_deadlines()
            || self.world.has_pending_transitions()
            || (!self.gnome_retry_frozen()
                && (self.gnome_retries.refresh_deadline.is_some()
                    || self
                        .gnome_retries
                        .deadlines
                        .values()
                        .any(|r| r.deadline().is_some())))
            || self.unlock_prune_deadline.is_some()
            || (!self.world.is_lock_frozen()
                && self
                    .kwin_wal_retries
                    .values()
                    .chain(self.x11_wal_retries.values())
                    .any(|r| r.deadline().is_some()))
    }

    fn async_gnome(&self) -> bool {
        self.profile == TargetProfile::LinuxGnome && !self.sync_plan_execution
    }

    // An empty layout diff cannot revoke a packet already waiting on disk.
    // Keep pending ownership and per-window budgets for the next live solve.
    fn fence_x11_hides(&mut self) {
        if self.profile != TargetProfile::LinuxX11 || self.sync_plan_execution {
            return;
        }
        if let Some(handles) = self.plan_hidden_handles.remove(&self.plan_id) {
            self.plan_id = self.plan_id.saturating_add(1);
            self.coordinator.mark_latest_plan_id(self.plan_id);
            self.x11_handoffs.interrupted_hides |= handles
                .iter()
                .any(|h| self.pending_x11_hides.contains_key(h));
        }
    }

    fn gnome_retry_frozen(&self) -> bool {
        self.world.is_lock_frozen()
            || self.gnome_retries.locked
            || self.unlock_prune_deadline.is_some()
    }

    fn tracks_gnome_hide(&self, handle: PlatformWindowHandle) -> bool {
        self.world.window_by_handle(handle).is_some_and(|wk| {
            let win = &self.world.windows()[wk];
            self.coordinator
                .tracks_wayland_hide(handle, win.pid, win.process_start_time)
        })
    }

    /// A lock or epoch boundary can produce an empty diff. Supersede the
    /// coordinator's authorization even when no replacement packet follows.
    fn fence_gnome_hides(&mut self) {
        self.pending_warp_pointer = None;
        self.bg_pointer_moved = None;
        self.last_pointer_pos = None;
        self.plan_id = self.plan_id.saturating_add(1);
        self.coordinator.mark_latest_plan_id(self.plan_id);
        self.plan_hidden_handles.clear();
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

    pub fn take_pending_coordinator_ops(&mut self) -> Vec<PendingCoordinatorOp> {
        self.pending_coordinator_ops.drain(..).collect()
    }

    pub fn take_pending_async_plans(&mut self) -> Vec<DispatchedPlanPacket> {
        let mut plans = Vec::new();
        let mut remaining = VecDeque::new();
        while let Some(op) = self.pending_coordinator_ops.pop_front() {
            match op {
                PendingCoordinatorOp::ExecutePlan(pkt) => plans.push(*pkt),
                other => remaining.push_back(other),
            }
        }
        self.pending_coordinator_ops = remaining;
        plans
    }

    pub fn take_pending_async_remaps(&mut self) -> Vec<PendingWalRemap> {
        let mut remaps = Vec::new();
        let mut remaining = VecDeque::new();
        while let Some(op) = self.pending_coordinator_ops.pop_front() {
            match op {
                PendingCoordinatorOp::RemapHandle(r) => remaps.push(r),
                other => remaining.push_back(other),
            }
        }
        self.pending_coordinator_ops = remaining;
        remaps
    }

    pub fn take_pending_async_native_states(
        &mut self,
    ) -> Vec<(CommandToken, PlatformWindowHandle, NativeWindowStateOp)> {
        let mut states = Vec::new();
        let mut remaining = VecDeque::new();
        while let Some(op) = self.pending_coordinator_ops.pop_front() {
            match op {
                PendingCoordinatorOp::SetNativeWindowState {
                    token, handle, op, ..
                } => {
                    states.push((token, handle, op));
                }
                other => remaining.push_back(other),
            }
        }
        self.pending_coordinator_ops = remaining;
        states
    }

    pub fn take_pending_async_reloads(&mut self) -> Vec<PendingReloadRequest> {
        self.pending_async_reloads.drain(..).collect()
    }

    pub fn take_pending_exec_jobs(&mut self) -> Vec<PendingExecJob> {
        self.pending_exec_jobs.drain(..).collect()
    }

    // Close diagnostic admission before any handoff which can wait for KDE.
    fn set_enabled(&mut self, value: bool) {
        #[cfg(target_os = "linux")]
        if let Some(enabled) = self.coordinator.kwin_debug_enabled() {
            enabled.store(value, Ordering::Release);
        }
        self.enabled = value;
    }

    /// Synchronizes effective dynamic runtime config toggles (`C4`, `C6`, `H4`, `H1`, `H2`) to the platform backend.
    pub(super) fn sync_runtime_backend_config(&self) {
        self.backend
            .on_runtime_config_changed(RuntimeBackendConfig {
                automatically_unhide_macos_hidden_apps: self.enabled
                    && !self.read_only_daemon
                    && self.config.automatically_unhide_macos_hidden_apps,
                focus_follows_mouse: self.enabled
                    && !self.read_only_daemon
                    && self.config.focus_follows_mouse.enabled,
                // Intentionally NOT gated by `enabled` so `reload-config` while disabled preserves
                // the updated setting for `enable on` (`H4`).
                use_physical_preset: self.config.linux.use_physical_preset,
                wm_active: self.enabled && !self.read_only_daemon,
                kde_modal_overlay: self.config.linux.kde.modal_overlay,
            });
    }

    /// True on backends without OS-native fullscreen Spaces (e.g. Linux X11), where the WM must
    /// hide/unhide `NativeFullscreen` windows across workspace switches and cover them with WAL (`C1`).
    const fn native_fullscreen_is_wm_managed(&self) -> bool {
        !matches!(
            hide_method_for_profile(self.profile),
            HideMethod::CornerPark
        )
    }

    /// Pushes a canonically sorted, dirty-diffed EWMH workspace/desktop/workarea snapshot on Linux
    /// X11 (`H1`, `M4`, `TDD.md §6.1, §8.2`).
    pub(super) fn sync_ewmh_desktops(&mut self) {
        if self.profile != TargetProfile::LinuxX11 {
            return;
        }
        let mut workspace_names: Vec<String> = self
            .world
            .workspaces()
            .values()
            .map(|w| w.name.as_str().to_owned())
            .collect();
        workspace_names.sort();
        let name_to_idx: BTreeMap<&str, u32> = workspace_names
            .iter()
            .enumerate()
            .map(|(idx, name)| (name.as_str(), u32::try_from(idx).unwrap_or(u32::MAX)))
            .collect();

        let focused_ws_name = self.world.workspaces()[self.world.global_focus().workspace]
            .name
            .as_str();
        let current_desktop = name_to_idx.get(focused_ws_name).copied().unwrap_or(0);

        let mut window_desktops: Vec<(PlatformWindowHandle, u32)> = self
            .world
            .windows()
            .iter()
            .filter_map(|(wk, win)| {
                let handle = win.platform_handle()?;
                let ws = self.world.window_workspace(wk)?;
                let ws_name = self.world.workspaces()[ws].name.as_str();
                let idx = name_to_idx.get(ws_name).copied()?;
                Some((handle, idx))
            })
            .collect();
        window_desktops.sort_unstable();

        // Single-monitor `_NET_WORKAREA` only; multi-monitor sets `None` so X11 deletes
        // `_NET_WORKAREA` cleanly (i3 parity, `H1`).
        let workarea = if self.world.monitor_order().len() == 1 {
            self.world
                .monitor_order()
                .first()
                .and_then(|&mk| self.world.monitors().get(mk))
                .map(|m| m.info.work_area)
        } else {
            None
        };

        let next = WorkspaceDesktopSnapshot {
            workspace_names,
            current_desktop,
            window_desktops,
            workarea,
        };
        if self.last_ewmh_desktops.as_ref() != Some(&next) {
            self.last_ewmh_desktops = Some(next.clone());
            self.backend.sync_ewmh_desktops(next);
        }
    }

    /// Fire-and-forget `start-at-login` synchronization (`H4`, `H8`).
    ///
    /// Never runs in `--read-only` or `--dry-run`, never suspends a `ShellTransaction`, and is
    /// status-diff idempotent across reloads (only fires when `desired` changed since last sync or
    /// on initial startup when `desired == true`).
    pub(super) fn sync_start_at_login(&mut self, is_startup: bool) {
        if self.read_only_daemon
            || !self.enabled
            || !self
                .backend
                .capabilities()
                .contains(BackendCapabilities::LOGIN_ITEM)
        {
            return;
        }
        let desired = self.config.start_at_login;
        if is_startup && !desired {
            self.start_at_login_synced = Some(false);
            return;
        }
        if self.start_at_login_synced == Some(desired) {
            return;
        }
        self.start_at_login_synced = Some(desired);
        let token = self.alloc_cmd_token();
        self.pending_bg_rpc_tokens
            .insert(token, BgRpcKind::LoginItem);
        self.backend.set_login_item_async(token, desired);
    }

    fn local_tray_details(&self) -> aero_platform::backend::MacTrayDetails {
        use aero_platform::backend::{MacTrayDetails, TrayApp};
        let mut details = MacTrayDetails::default();
        if self.profile == TargetProfile::MacOs {
            self.populate_inline_details(&mut details);
            details.config_path.clone_from(&self.config_path);
            details.explicit = self.explicit_config_path.is_some();
            details.native_tabs = self.config.experimental_native_tabs;
        }
        let mut groups = BTreeMap::new();
        for (key, win) in self.world.windows() {
            if !win.is_alive() {
                continue;
            }
            let Some(ws) = self.world.window_workspace(key) else {
                continue;
            };
            let name = self.world.workspaces()[ws].name.as_str();
            let fallback = if win.app_id.is_empty() {
                win.app_name.as_str()
            } else {
                ""
            };
            let pid = if win.app_id.is_empty() && fallback.is_empty() {
                win.pid
            } else {
                0
            };
            let entry = groups
                .entry((name, win.app_id.as_str(), fallback, pid))
                .or_insert_with(|| {
                    let rule = self.config.effective_app_launch_rule(&win.app_id);
                    if self.inline.profiles.conflicts(&win.app_id, rule.as_ref()) {
                        details.platform_specific_rules.insert(win.id.0);
                    }
                    TrayApp {
                        id: win.app_id.clone(),
                        name: win.app_name.clone(),
                        pid: win.pid,
                        count: 0,
                        token: if win.app_id.trim().is_empty() {
                            0
                        } else {
                            win.id.0
                        },
                        floating: rule.as_ref().is_some_and(|r| r.floating),
                        workspace: rule
                            .and_then(|r| r.workspace)
                            .map(|w| w.as_str().to_owned()),
                    }
                });
            entry.count += 1;
        }
        for ((ws, _, _, _), app) in groups {
            details
                .by_workspace
                .entry(ws.to_owned())
                .or_default()
                .push(app);
        }
        details
    }

    /// Pushes a coalesced, dirty-diffed [`TrayMenuState`] off-Brain (`TDD.md §6.1, §7.3.4`).
    pub(super) fn sync_tray_state(&mut self) {
        if !self
            .backend
            .capabilities()
            .contains(BackendCapabilities::TRAY_ICON)
        {
            return;
        }
        let gf = self.world.global_focus();
        let active_workspace = self.world.workspaces()[gf.workspace]
            .name
            .as_str()
            .to_owned();
        let focused_monitor_id = self
            .world
            .monitors()
            .get(self.world.workspaces()[gf.workspace].monitor())
            .map(|m| m.info.id.clone());
        let mut workspaces: Vec<String> = self
            .world
            .workspaces()
            .values()
            .map(|w| w.name.as_str().to_owned())
            .collect();
        workspaces.sort();
        let mut visible_workspaces = Vec::new();
        if self.profile == TargetProfile::MacOs {
            for &key in self.world.monitor_order() {
                let monitor = &self.world.monitors()[key];
                if !monitor.is_virtual_fallback {
                    let name = &self.world.workspaces()[monitor.visible_workspace()].name;
                    visible_workspaces.push((monitor.info.id.clone(), name.as_str().to_owned()));
                }
            }
        }
        let mac = if matches!(
            self.profile,
            TargetProfile::MacOs | TargetProfile::LinuxKde | TargetProfile::Windows
        ) {
            let mac = self.local_tray_details();
            self.revalidate_rule_write(&mac);
            workspaces.sort_by_key(|name| !mac.by_workspace.contains_key(name));
            mac
        } else {
            aero_platform::backend::MacTrayDetails::default()
        };
        // Shell already owns these handles. Keep the app metadata local.
        let mut workspace_window_counts = Vec::new();
        let mut workspace_window_ids = Vec::new();
        let mut workspace_window_tokens = Vec::new();
        if self.profile == TargetProfile::LinuxGnome {
            workspace_window_counts.resize(workspaces.len(), 0);
            workspace_window_ids.resize_with(workspaces.len(), Vec::new);
            workspace_window_tokens.resize_with(workspaces.len(), Vec::new);
            for (key, win) in self.world.windows() {
                if !win.is_alive() {
                    continue;
                }
                if let Some(ws) = self.world.window_workspace(key) {
                    let name = self.world.workspaces()[ws].name.as_str();
                    if let Ok(i) = workspaces.binary_search_by(|s| s.as_str().cmp(name)) {
                        workspace_window_counts[i] += 1;
                        if let Some(handle) = win.platform_handle() {
                            workspace_window_ids[i].push(handle.0);
                            workspace_window_tokens[i].push(if win.app_id.trim().is_empty() {
                                0
                            } else {
                                win.id.0
                            });
                        }
                    }
                }
            }
        }
        let next = TrayMenuState {
            workspace_window_counts,
            workspace_window_ids,
            workspace_window_tokens,
            workspace_labels: self.config.workspace_labels.clone(),
            config_editor: self.profile == TargetProfile::LinuxGnome,
            mac,
            visible_workspaces,
            active_workspace,
            active_mode: self.active_mode.clone(),
            enabled: self.enabled,
            read_only: self.read_only_daemon,
            workspaces,
            focused_monitor_id,
            wal_warning: self.wal_warning_active.clone(),
            login_item_warning: self.login_item_warning.clone(),
        };
        if self.last_tray_state.as_ref() != Some(&next) {
            self.last_tray_state = Some(next.clone());
            self.backend.update_tray_state(next);
        }
    }

    /// Enqueues `after-startup-command` at most once strictly after IPC bind/serve, initial keymap
    /// installation, and initial window adoption kick-off (`H1`), and triggers one-shot startup
    /// `start-at-login` synchronization (`H4`, `H8`).
    pub fn enqueue_after_startup_command(&mut self) -> bool {
        self.launch_placement_ready = true;
        if !self.after_startup_dispatched {
            self.sync_start_at_login(true);
        }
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
            hotkey_at: None,
            hotkey_epoch: None,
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

    fn push_observed_platform_event(&mut self, event: PlatformEvent, epoch: u64) {
        if matches!(event, PlatformEvent::SessionUnlocked { .. }) {
            self.inline.unlocked_epoch = epoch;
        }
        self.push_platform_event(event);
    }

    /// Pushes an incoming [`PlatformEvent`] into its proper scheduling lane (`TDD.md §6.2.1`).
    pub fn push_platform_event(&mut self, event: PlatformEvent) {
        // Direct (non-actor) intake must revoke before the scheduling lanes drain too.
        if self.profile == TargetProfile::MacOs
            && matches!(event, PlatformEvent::SessionLocked { .. })
        {
            self.inline.locked = true;
            self.inline.cancel();
        }
        if let Some(probe) = &mut self.loaded {
            probe.observe_intake(&event);
        }
        match event {
            PlatformEvent::ConfigureGeometryObserved {
                handle,
                tx_gen,
                rect,
                left_mouse_down,
                at,
            } => {
                if !self.superseded_geometry(handle, tx_gen) {
                    self.bg_geometry.insert(
                        handle,
                        GeometrySample {
                            rect,
                            down: left_mouse_down,
                            at,
                            generation: tx_gen,
                            before_mac_show: false,
                        },
                    );
                }
            }
            PlatformEvent::WindowGeometryObserved {
                handle,
                rect,
                left_mouse_down,
                at,
            } => {
                // Coalesce releases even if Stage A claims before the drain.
                // An older sample must not resurrect a superseded press.
                let before_mac_show = self.mac_show_queued(handle);
                if self
                    .bg_geometry
                    .get(&handle)
                    .is_some_and(|s| (before_mac_show || s.before_mac_show) && s.at > at)
                {
                    return;
                }
                self.bg_geometry.insert(
                    handle,
                    GeometrySample {
                        rect,
                        down: left_mouse_down,
                        at,
                        generation: self.tx_gen,
                        before_mac_show,
                    },
                );
            }
            PlatformEvent::PointerMoved { point, hit, at } => {
                self.bg_pointer_moved = Some((point, hit, at));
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
                // KGlobalAccel teardown can trail popup admission. The popup
                // owns all chords in this mode, including modified ones.
                if self.kde_modal_active() {
                    return;
                }
                self.advance_now(at);
                self.auto_unlock_on_live_activity();
                self.enqueue_hotkey_binding(binding_id, false, at);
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

        let effective_ro = self.read_only_daemon || connection_read_only;
        // Local desktop activation uses the authenticated IPC transport, never
        // a caller-provided PID, path or launch command. This also covers X11.
        if request.args == ["internal-open-settings"] {
            let reply = self.activate_settings(request, effective_ro);
            self.push_ipc_reply(request_id, reply);
            return;
        }
        self.auto_unlock_on_live_activity();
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
                    "AeroGrid is disabled (run 'aerogrid enable on' to re-enable)",
                    &self.server_version_and_hash,
                ),
            );
            return;
        }

        // Direct, non-runtime callers use the same opt-in and targeting rules.
        #[cfg(target_os = "linux")]
        if self.async_kde()
            && runtime::bare_kwin_debug(&request)
            && let Some(snapshot) = self.coordinator.kwin_wal_timings()
        {
            self.push_ipc_reply(
                request_id,
                ServerAnswer::ok(snapshot, &self.server_version_and_hash),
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
            hotkey_at: None,
            hotkey_epoch: None,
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

    fn expire_gnome_wal_retries(&mut self) {
        if !self.gnome_retry_frozen()
            && self
                .gnome_retries
                .refresh_deadline
                .is_some_and(|at| self.now >= at)
        {
            self.gnome_retries.refresh_deadline = None;
            if !self.enabled
                && self
                    .gnome_retries
                    .obligations
                    .keys()
                    .any(|&h| self.tracks_gnome_hide(h))
            {
                self.backend.request_full_refresh(self.topology_epoch);
            }
        }
        if !self.gnome_retry_frozen()
            && self
                .gnome_retries
                .deadlines
                .values()
                .any(|r| r.deadline().is_some_and(|at| self.now >= at))
        {
            // Eligible GNOME retries already contribute a hide to the diff.
            // A blocked retry alone must not renew unrelated pending hides.
            self.emit_layout_plan_inner(false);
            // Spend even if a pending native transition prevented dispatch.
            for retry in self.gnome_retries.deadlines.values_mut() {
                if retry.deadline().is_some_and(|at| self.now >= at) {
                    *retry = StorageRetry::Exhausted;
                }
            }
        }
    }

    fn expire_mac_move(&mut self) {
        if self
            .mac_move
            .and_then(|m| m.first_frame_at)
            .is_some_and(|at| self.now.0.saturating_sub(at.0) > CLICK_INTENT_GRACE_US)
        {
            self.flush_mac_frame();
            self.mac_move = None;
            self.left_mouse_down = false;
            self.option_press = None;
        }
    }

    /// Sweeps RPC deadlines (`1.5 s`), `PendingTransition` expirations, and Echo FSM deadlines.
    pub fn expire_deadlines(&mut self, now: SimInstant) {
        self.advance_now(now);
        self.expire_rule_write(self.now);
        self.expire_mac_move();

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
        if let Some(deadline) = self.unlock_prune_deadline
            && self.now >= deadline
        {
            self.unlock_prune_deadline = None;
            let live: BTreeSet<PlatformWindowHandle> = self
                .world
                .windows()
                .values()
                .filter_map(aero_core::WindowNode::platform_handle)
                .collect();
            self.world.unlock_and_prune_dead_tombstones(&live);
            self.lock_frozen_handles.clear();
            if self.profile == TargetProfile::MacOs {
                self.sync_tray_state();
            }
            self.resume_after_refresh();
            self.sync_ewmh_desktops();
        }

        // 3. Focus Echo FSM post-settle reconciliation check (compare against real native focus!).
        if self.focus_fsm.poll_reconcile_check(self.now)
            && let Some(wk) = self.world.global_focus().window
            && let Some(handle) = self.world.windows()[wk].platform_handle()
            && self.last_observed_native_focus != Some(handle)
        {
            self.last_dispatched_focus = None;
            self.emit_layout_plan_inner(false);
        }

        if self.experimental_minimize {
            let mut release = false;
            for p in self.mac_parks.values_mut() {
                if p.held && self.now >= p.transfer_deadline {
                    p.held = false;
                    release = true;
                }
            }
            if release {
                self.emit_layout_plan();
            }
        }

        self.expire_gnome_wal_retries();
        self.retry_failed_hides();
        // 4. Geometry Echo FSM deadline sweep (`Applying` retries & `Clamped` breaker).
        let geo_effects = self
            .geometry_fsm
            .expire_configures(self.now, self.async_gnome() || self.async_kde());
        self.unobserved_moves
            .extend(geo_effects.exhausted_unobserved);
        for (handle, min_size) in geo_effects.newly_clamped {
            if let Some(wk) = self.world.window_by_handle(handle) {
                self.world
                    .set_window_manageability(wk, Manageability::Clamped { min_size });
            }
        }

        for handle in geo_effects.settled_to_idle {
            if let Some(wk) = self.world.window_by_handle(handle)
                && matches!(
                    self.world.windows()[wk].manageability,
                    Manageability::Clamped { .. }
                )
            {
                self.world
                    .set_window_manageability(wk, Manageability::Managed);
            }
        }
        if !geo_effects.retry_handles.is_empty() {
            for handle in geo_effects.retry_handles {
                let _ = self.last_dispatched_rects.remove(&handle);
            }
            self.emit_layout_plan_inner(false);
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

    /// Applies an off-Brain `auto-reload-config` watcher or manual Settings reload when writable,
    /// live, and idle between Lane-2 transactions (`TDD.md §4.1, §6.2.2`).
    pub(super) fn apply_background_config_reload(
        &mut self,
        loaded: LoadedConfigSource,
        allow_when_disabled: bool,
    ) -> ServerAnswer {
        if self.read_only_daemon {
            return ServerAnswer::fail(
                "Command 'reload-config' is forbidden in --read-only mode",
                &self.server_version_and_hash,
            );
        }
        if self.shutdown_requested || (!self.enabled && !allow_when_disabled) {
            return ServerAnswer::fail(
                "AeroGrid is disabled (run 'aerogrid enable on' to re-enable)",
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
        // A no-op IPC command is not an authoritative unlock snapshot. The
        // grace deadline is also the fallback trigger for deferred restores.
        if self.async_gnome()
            || (self.profile == TargetProfile::LinuxX11 && !self.sync_plan_execution)
        {
            return;
        }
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
            if self.profile == TargetProfile::MacOs {
                self.sync_tray_state();
            }
        }
    }

    fn kde_modal_active(&self) -> bool {
        self.profile == TargetProfile::LinuxKde
            && self.config.linux.kde.modal_overlay
            && self.active_mode.as_deref().is_some_and(|active| {
                active != "main"
                    && self.config.keymaps.iter().any(|map| {
                        map.mode == active
                            && aero_platform::mode_needs_modal_grab(active, &map.bindings)
                    })
            })
    }

    fn reduce_registered_hotkey(
        &mut self,
        binding_id: u32,
        registration: Option<CommandToken>,
        mode: &str,
        at: SimInstant,
    ) {
        // Carbon and KWin presses follow queued BindingsApplied replies.
        // Never resolve a stale ordinal against the next registration.
        if self.enabled
            && !self.hotkeys_suspended
            && !self.read_only_daemon
            && !self.shutdown_requested
            && registration == self.latest_bindings_token
            && self.active_mode.as_deref() == Some(mode)
        {
            self.advance_now(at);
            self.auto_unlock_on_live_activity();
            self.enqueue_hotkey_binding(binding_id, false, at);
        }
    }

    fn shell_has_enable_resume(shell: &Shell<CmdArgs>) -> bool {
        match shell {
            Shell::Empty => false,
            Shell::Cmd(cmd) => matches!(
                cmd,
                CmdArgs::Enable {
                    target_state: aero_cli_args::ToggleArg::On | aero_cli_args::ToggleArg::Toggle,
                    ..
                }
            ),
            Shell::Pipe(items) | Shell::And(items) | Shell::Or(items) | Shell::Seq(items) => {
                items.iter().any(Self::shell_has_enable_resume)
            }
        }
    }

    fn disabled_resume_mode(&self) -> Option<&str> {
        if let Some(main) = self.config.modes.get("main")
            && main
                .bindings
                .values()
                .any(|b| Self::shell_has_enable_resume(&b.commands))
        {
            return Some("main");
        }
        self.config
            .modes
            .iter()
            .find(|(_, cfg)| {
                cfg.bindings
                    .values()
                    .any(|b| Self::shell_has_enable_resume(&b.commands))
            })
            .map(|(name, _)| name.as_str())
    }

    fn disabled_resume_keymap(&self) -> (String, Arc<aero_platform::CompiledKeymap>) {
        let Some(mode_name) = self.disabled_resume_mode() else {
            return (
                String::new(),
                Arc::new(aero_platform::CompiledKeymap::default()),
            );
        };
        let Some(mode_cfg) = self.config.modes.get(mode_name) else {
            return (
                String::new(),
                Arc::new(aero_platform::CompiledKeymap::default()),
            );
        };
        let Some(keymap) = self.config.keymaps.iter().find(|km| km.mode == mode_name) else {
            return (
                String::new(),
                Arc::new(aero_platform::CompiledKeymap::default()),
            );
        };
        let bindings: Vec<_> = keymap
            .bindings
            .iter()
            .filter(|binding| {
                binding
                    .id
                    .checked_sub(1)
                    .and_then(|v| usize::try_from(v).ok())
                    .and_then(|idx| mode_cfg.bindings.values().nth(idx))
                    .is_some_and(|b| Self::shell_has_enable_resume(&b.commands))
            })
            .cloned()
            .collect();
        if bindings.is_empty() {
            return (
                String::new(),
                Arc::new(aero_platform::CompiledKeymap::default()),
            );
        }
        (
            "disabled".to_owned(),
            Arc::new(aero_platform::CompiledKeymap {
                mode: "disabled".to_owned(),
                bindings,
            }),
        )
    }

    fn enqueue_hotkey_binding(&mut self, binding_id: u32, repeating: bool, at: SimInstant) {
        if self.read_only_daemon || self.hotkeys_suspended {
            return;
        }
        let mode_name = if self.enabled {
            let Some(mode_name) = self.active_mode.clone() else {
                return;
            };
            mode_name
        } else {
            let Some(mode_name) = self.disabled_resume_mode() else {
                return;
            };
            mode_name.to_owned()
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
        if !self.enabled && !Self::shell_has_enable_resume(&shell) {
            return;
        }
        if repeating && !aero_config::keymap::is_relative_resize(&shell) {
            return;
        }
        self.hub.publish(&ServerEvent::BindingTriggered {
            mode: mode_name.clone(),
            binding: binding_label.clone(),
        });
        let hotkey_epoch = self
            .loaded
            .as_ref()
            .and_then(|probe| probe.capture_hotkey_epoch(self.gnome_retries.epoch, binding_id, at));
        self.lane2_tx_queue.push_back(QueuedTransaction {
            hotkey_at: Some(at),
            hotkey_epoch,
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

    #[allow(clippy::too_many_lines)]
    fn reduce_lane1_event(&mut self, event: PlatformEvent) {
        match event {
            PlatformEvent::ShutdownRequested => self.handle_shutdown_requested(),
            PlatformEvent::SessionLocked { at } => self.handle_session_locked(at),
            PlatformEvent::SessionUnlocked { at } => self.handle_session_unlocked(at),
            PlatformEvent::KWinFullRefresh {
                monitors,
                live_windows,
                minimize_ownership_known,
                at,
            } => {
                self.handle_bridge_reconnected(
                    None,
                    true,
                    monitors,
                    live_windows,
                    minimize_ownership_known,
                    at,
                );
                if let Some(probe) = &mut self.loaded {
                    probe.hello_reduced(false);
                }
            }
            PlatformEvent::BridgeReconnected {
                gnome,
                monitors,
                live_windows,
                minimize_ownership_known,
                at,
            } => {
                let has_gnome = gnome.is_some();
                self.handle_bridge_reconnected(
                    gnome.as_deref(),
                    false,
                    monitors,
                    live_windows,
                    minimize_ownership_known,
                    at,
                );
                if let Some(probe) = &mut self.loaded {
                    probe.hello_reduced(has_gnome);
                }
            }
            PlatformEvent::MonitorTopologyChanged { epoch, monitors } => {
                self.handle_monitor_topology_changed(epoch, monitors);
            }
            PlatformEvent::X11WindowCreated { info, lifetime, at } => {
                self.advance_now(at);
                self.x11_lifetimes.insert(info.handle, lifetime);
                self.handle_window_created(*info, at);
            }
            PlatformEvent::MacWindowCreated { info, lifetime, at } => {
                self.advance_now(at);
                self.mac_lifetimes.insert(info.handle, lifetime);
                self.handle_window_created(*info, at);
            }
            PlatformEvent::MacWindowDiscovered { info, lifetime, at } => {
                self.advance_now(at);
                self.mac_lifetimes.insert(info.handle, lifetime);
                self.handle_window_created_inner(*info, at, true, false);
            }
            PlatformEvent::WindowDiscovered { info, at } => {
                self.advance_now(at);
                self.handle_window_created_inner(*info, at, true, false);
            }
            PlatformEvent::WindowCreated { info, at } => {
                self.advance_now(at);
                self.handle_window_created(info, at);
            }
            PlatformEvent::X11Minimized {
                handle,
                previous,
                lifetime,
                at,
            } => {
                self.handle_x11_minimized(handle, previous, lifetime, at);
            }
            PlatformEvent::X11WindowDestroyed {
                handle,
                lifetime,
                at,
            } => {
                if self.x11_lifetimes.get(&handle) != Some(&lifetime) {
                    return;
                }
                self.advance_now(at);
                self.confirm_managed_destroy(handle);
                self.x11_lifetimes.remove(&handle);
                self.handle_window_destroyed(handle);
            }
            PlatformEvent::WindowDestroyed { handle, at } => {
                if self.x11_lifetimes.contains_key(&handle) {
                    return;
                }
                self.advance_now(at);
                if !self.coordinator.kwin_receipts() {
                    self.confirm_managed_destroy(handle);
                }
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
            PlatformEvent::PointerMoved { point, hit, at } => {
                self.advance_now(at);
                self.handle_pointer_moved(point, hit, at);
            }
            PlatformEvent::LeftMouseDown { point, alt, at } => {
                self.advance_now(at);
                self.handle_left_mouse_down(point, alt, at);
            }
            PlatformEvent::LeftMouseUp { point, at } => {
                self.advance_now(at);
                if self.last_left_mouse_down_at.is_none_or(|down| down <= at) {
                    self.handle_left_mouse_up(point, at);
                    self.option_press = None;
                }
            }
            PlatformEvent::GnomeBindingReplayFailed { permit, at } => {
                self.advance_now(at);
                if permit.claim() {
                    self.urgent_exit_mode_to_main();
                }
            }
            PlatformEvent::TrayAction { action, at } => {
                self.advance_now(at);
                self.handle_tray_action(action);
            }
            PlatformEvent::UserDragStarted {
                handle,
                alt_move_start,
                at,
            } => {
                self.advance_now(at);
                self.start_native_drag(handle, alt_move_start, at);
            }
            PlatformEvent::BridgeDragCancelled { at } => {
                self.advance_now(at);
                self.last_native_drag_end =
                    Some(self.last_native_drag_end.map_or(at, |t| t.max(at)));
                if self
                    .active_user_drag
                    .as_ref()
                    .is_some_and(|drag| drag.native_start.is_some_and(|start| start <= at))
                {
                    self.abort_active_user_drag();
                }
            }
            PlatformEvent::UserDragEnded {
                move_only,
                handle,
                final_rect,
                pointer,
                at,
            } => {
                self.advance_now(at);
                self.last_native_drag_end =
                    Some(self.last_native_drag_end.map_or(at, |t| t.max(at)));
                if self.active_user_drag.as_ref().is_some_and(|drag| {
                    drag.handle == handle && drag.native_start.is_some_and(|start| start <= at)
                }) && self.geometry_fsm.on_user_drag_ended(handle, final_rect)
                {
                    self.commit_user_drag(handle, final_rect, pointer, move_only);
                }
            }
            PlatformEvent::ExternalDesktopSwitchRequested { workspace, at } => {
                self.advance_now(at);
                self.handle_external_desktop_switch(&workspace);
            }
            PlatformEvent::ExternalMoveWindowToDesktopRequested {
                handle,
                workspace,
                at,
            } => {
                self.advance_now(at);
                self.handle_external_move_window_to_desktop(handle, &workspace);
            }
            PlatformEvent::ExternalCloseWindowRequested { handle, at } => {
                self.advance_now(at);
                self.handle_external_close_window(handle);
            }
            PlatformEvent::ExternalActivateWindowRequested { handle, at } => {
                self.advance_now(at);
                self.handle_external_activate_window(handle);
            }
            PlatformEvent::KWinRetired { handle } => {
                if self.coordinator.kwin_receipts() {
                    self.confirm_managed_destroy(handle);
                }
            }
            PlatformEvent::KWinRestored {
                handle,
                tx_gen,
                hide_gen,
            } => {
                self.confirm_kwin_restore(handle, tx_gen, hide_gen);
            }
            PlatformEvent::X11Viewable {
                lifetime,
                handle,
                tx_gen,
                topology_epoch,
                pid,
                start,
            } => {
                if self.profile == TargetProfile::LinuxX11
                    && self.topology_epoch == topology_epoch
                    && self.x11_lifetimes.get(&handle).copied() == lifetime
                {
                    if self.pending_native_shows.get(&handle) == Some(&(tx_gen, topology_epoch))
                        && self.world.window_by_handle(handle).is_some_and(|wk| {
                            let win = &self.world.windows()[wk];
                            (win.pid, win.process_start_time) == (pid, start)
                        })
                    {
                        self.pending_native_shows.remove(&handle);
                    }
                    self.confirm_native_show(
                        handle,
                        tx_gen,
                        crate::coordinator::ShowEvidence::X11Viewable {
                            pid,
                            start,
                            lifetime,
                        },
                    );
                }
            }
            PlatformEvent::GnomeFrameApplied {
                handle,
                tx_gen,
                epoch,
                at,
            } => {
                self.advance_now(at);
                self.confirm_gnome_frame(handle, tx_gen, epoch);
            }
            PlatformEvent::LateConfigureReadback {
                handle,
                tx_gen,
                rect,
                at,
            } => {
                self.advance_now(at);
                let tol = self.tolerance_for_handle(Some(handle));
                self.retire_provisional_kwin_show(handle, tx_gen);
                self.confirm_kwin_geometry(handle, tx_gen, rect, tol);
            }
            PlatformEvent::ApplyOutcome { outcome, at } => {
                self.advance_now(at);
                self.reduce_apply_outcome(outcome, at);
            }
            PlatformEvent::RpcResult { token, result, at } => {
                self.advance_now(at);
                self.resume_suspended_rpc(token, result);
            }
            PlatformEvent::MacHotkeyPressed {
                binding_id,
                registration,
                mode,
                at,
            } => {
                self.reduce_registered_hotkey(binding_id, registration, &mode, at);
            }
            PlatformEvent::KdeModalHotkeyPressed {
                binding_id,
                registration,
                mode,
                at,
            } => {
                self.reduce_registered_hotkey(binding_id, Some(registration), &mode, at);
            }
            PlatformEvent::HotkeyRepeat {
                binding_id,
                registration,
                mode,
                permit,
                at,
            } => {
                // Never reinterpret a queued ordinal in another mode, wake a locked
                // session or save up resizes behind a stalled command.
                if permit.claim()
                    && registration == self.latest_bindings_token
                    && self.active_mode.as_ref() == Some(&mode)
                    && !self.shutdown_requested
                    && !self.world.is_lock_frozen()
                    && self.unlock_prune_deadline.is_none()
                    && self.lane1_os_queue.is_empty()
                    && self.active_tx.is_none()
                    && self.lane2_tx_queue.is_empty()
                    && self.now.saturating_duration_since_us(at) <= 100_000
                {
                    self.enqueue_hotkey_binding(binding_id, true, at);
                }
            }
            PlatformEvent::WindowGeometryObserved { .. }
            | PlatformEvent::ConfigureGeometryObserved { .. }
            | PlatformEvent::WindowTitleChanged { .. }
            | PlatformEvent::FullRefreshRequested { .. }
            | PlatformEvent::HotkeyTriggered { .. } => {}
        }
    }

    fn interrupt_gnome_hides(&mut self, lost: Option<PlatformWindowHandle>) {
        if let Some(handle) = lost {
            if !matches!(
                self.gnome_retries.pending.remove(&handle),
                Some(PendingGnomeHide::InFlight(_))
            ) {
                return;
            }
        } else if self.gnome_retries.pending.is_empty() {
            return;
        }
        // The coordinator fences the whole packet, not just the lost client.
        for state in self.gnome_retries.pending.values_mut() {
            *state = PendingGnomeHide::Interrupted;
        }
        self.gnome_retries.resume_shows = true;
        self.fence_gnome_hides();
    }

    fn reset_dispatch_state(&mut self) {
        self.reset_geometry_dispatch();
        self.last_dispatched_focus = None;
        self.last_observed_native_focus = None;
        self.focus_fsm.clear();
    }

    fn reset_geometry_dispatch(&mut self) {
        self.last_dispatched_rects.clear();
        self.last_dispatched_floating.clear();
        self.bg_geometry.clear();
        let clamped_windows: Vec<WindowKey> = self
            .world
            .windows()
            .iter()
            .filter_map(|(wk, w)| {
                matches!(w.manageability, Manageability::Clamped { .. }).then_some(wk)
            })
            .collect();
        for wk in clamped_windows {
            self.world
                .set_window_manageability(wk, Manageability::Managed);
        }
        self.geometry_fsm.clear_all();
    }

    fn handle_session_locked(&mut self, at: SimInstant) {
        self.inline.cancel();
        self.advance_now(at);
        self.fence_x11_hides();
        if self.profile == TargetProfile::LinuxX11 && !self.sync_plan_execution {
            self.unlock_prune_deadline = None;
        }
        self.gnome_retries.locked = self.async_gnome();
        if self.gnome_retries.locked {
            self.unlock_prune_deadline = None;
            if self.gnome_retries.pending.is_empty() {
                // A show-only packet can still be waiting at admission.
                self.fence_gnome_hides();
            } else {
                self.interrupt_gnome_hides(None);
            }
            // No feedback is required during lock. Re-solve even a previously
            // clamped, undelivered restore if unlock gets no fresh snapshot.
            self.reset_dispatch_state();
        }
        self.abort_active_user_drag();
        self.left_mouse_down = false;
        self.lock_frozen_handles = self
            .world
            .windows()
            .values()
            .filter_map(aero_core::WindowNode::platform_handle)
            .collect();
        self.world.set_lock_frozen(true);
        if self.profile == TargetProfile::MacOs {
            self.inline.locked = true;
            self.unlock_prune_deadline = None;
            self.sync_tray_state();
        }
    }

    fn handle_session_unlocked(&mut self, at: SimInstant) {
        self.inline.locked = false;
        self.advance_now(at);
        if self.async_gnome() && !self.gnome_retries.locked {
            self.handle_session_locked(self.now);
        }
        self.gnome_retries.locked = false;
        // Request a full OS refresh first and hold `lock_frozen` for the 1.5s unlock settle grace
        // so reappearing windows restore before `Dead` tombstones are pruned (`TDD.md §6.4`).
        let grace_start = if self.async_gnome() { self.now } else { at };
        self.unlock_prune_deadline =
            Some(grace_start.saturating_add_us(PENDING_TRANSITION_TIMEOUT_US));
        self.backend.request_full_refresh(self.topology_epoch);
        self.emit_layout_plan();
    }

    fn renew_gnome_restore(&mut self, handle: PlatformWindowHandle, tx_gen: u64) {
        let Some(epoch) = self.gnome_retries.epoch else {
            return;
        };
        // Stage B may have renewed the hide after an enabled refresh. Check
        // the generation actually accepted, never the last planned one.
        if self.gnome_retries.obligations.get(&handle) != Some(&GnomeRestore::AwaitHidden)
            || !self.tracks_gnome_hide(handle)
            || self.coordinator.gnome_hide_generation(handle, epoch) != Some(tx_gen)
        {
            return;
        }
        self.gnome_retries
            .obligations
            .insert(handle, GnomeRestore::Owned);
        if !self.enabled {
            self.resume_after_refresh();
        }
    }

    fn confirm_gnome_frame(&mut self, handle: PlatformWindowHandle, tx_gen: u64, epoch: u64) {
        if self.gnome_retries.epoch != Some(epoch)
            || !self.coordinator.awaits_show(handle, (tx_gen, epoch))
        {
            return;
        }
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        let win = &self.world.windows()[wk];
        self.wal_seq = self.wal_seq.saturating_add(1);
        self.pending_coordinator_ops
            .push_back(PendingCoordinatorOp::ConfirmShow(
                crate::coordinator::ShowReceipt {
                    handle,
                    tx_gen,
                    topology_epoch: epoch,
                    evidence: crate::coordinator::ShowEvidence::GnomeFrame {
                        pid: win.pid,
                        start: win.process_start_time,
                    },
                    monitors: self.wal_monitor_entries(),
                    wal_seq: self.wal_seq,
                    now_ms: self.now.0 / 1_000,
                },
            ));
        // Confirmation may still lose to an admitted hide or a failed prune.
        // Restore dispatch and snapshot reconciliation consult committed
        // ownership, so a successful prune disables replay automatically.
    }

    fn reconcile_disable_snapshot(
        &mut self,
        snapshot: &aero_platform::backend::GnomeSnapshot,
        live: &[WindowCreationInfo],
    ) {
        let same_stream = self.gnome_retries.epoch == Some(snapshot.epoch);
        self.gnome_retries.epoch = Some(snapshot.epoch);
        let mut pending = BTreeMap::new();
        for w in live {
            let h = w.handle;
            if (!self.enabled && !self.gnome_retries.obligations.contains_key(&h))
                || !self
                    .coordinator
                    .tracks_wayland_hide(h, w.pid, w.process_start_time)
            {
                continue;
            }
            let Some(wk) = self.world.window_by_handle(h) else {
                continue;
            };
            let win = &self.world.windows()[wk];
            if (win.pid, win.process_start_time) != (w.pid, w.process_start_time)
                || matches!(win.placement(), WindowPlacement::NativeMinimized { .. })
                || (w.is_minimized && !snapshot.ambiguous.contains(&h))
            {
                continue;
            }
            // A visible sample may predate a queued hide. Neither that nor
            // legacy/contradictory metadata authorizes a compensating show.
            let evidence = if snapshot.ambiguous.contains(&h) || win.is_pending_native_transition()
            {
                GnomeRestore::Uncertain
            } else if snapshot.owned.contains(&h) {
                // New stream, new authority: never carry a previous command.
                GnomeRestore::Owned
            } else if same_stream {
                GnomeRestore::AwaitHidden
            } else {
                continue;
            };
            pending.insert(h, evidence);
        }
        self.gnome_retries.obligations = pending;
    }

    #[allow(clippy::too_many_lines)]
    fn handle_bridge_reconnected(
        &mut self,
        gnome: Option<&aero_platform::backend::GnomeSnapshot>,
        kwin_refresh: bool,
        monitors: Vec<MonitorInfo>,
        live_windows: Vec<WindowCreationInfo>,
        minimize_ownership_known: bool,
        at: SimInstant,
    ) {
        // The first Hello has no previous authenticated layout to fence.
        // Avoid an empty startup WAL write (including in read-only mode).
        let selective_prune =
            !self.read_only_daemon && gnome.is_some() && self.gnome_retries.epoch.is_some();
        let same_stream =
            gnome.is_some_and(|snapshot| self.gnome_retries.epoch == Some(snapshot.epoch));
        if self.async_gnome() {
            if gnome.is_some_and(|snapshot| {
                self.gnome_retries
                    .epoch
                    .is_some_and(|epoch| snapshot.epoch < epoch)
            }) {
                return;
            }
            // Stage B validates the fence under the ownership mutex. Once
            // fenced, every accepted hide is visible to the snapshot below.
            self.fence_gnome_hides();
            if let Some(snapshot) = gnome {
                self.reconcile_disable_snapshot(snapshot, &live_windows);
            }
        }
        self.advance_now(at);
        self.abort_active_user_drag();
        self.left_mouse_down = false;

        let live_handles: BTreeSet<PlatformWindowHandle> =
            live_windows.iter().map(|w| w.handle).collect();

        if self
            .settings_window_handle
            .is_some_and(|h| !live_handles.contains(&h))
        {
            self.settings_window_handle = None;
        }

        // Reconnect snapshot is authoritative: clear lock freeze via 3-way reconciliation so
        // `closed_windows_cache` restores surviving windows and prunes `Dead` tombstones (`R2-C1`).
        if !self.gnome_retries.locked {
            self.unlock_prune_deadline = None;
            self.lock_frozen_handles.clear();
            self.world.unlock_and_prune_dead_tombstones(&live_handles);
        }

        if !monitors.is_empty() {
            self.topology_epoch = self.topology_epoch.saturating_add(1);
            let mut settings = build_core_settings(&self.config, &monitors);
            self.runtime_gaps.apply_to(&mut settings);
            self.world.settings = settings;
            self.world.sync_monitors(monitors);
            self.update_editor_monitors();
        }

        // Prune any windows that disappeared while the compositor bridge was disconnected
        // (e.g., closed on another VT or crashed while locked).
        let stale_handles: Vec<PlatformWindowHandle> = self
            .world
            .windows()
            .values()
            .filter_map(aero_core::WindowNode::platform_handle)
            .filter(|h| !live_handles.contains(h))
            .collect();
        for stale in stale_handles {
            self.remove_handle_bookkeeping(stale, self.async_gnome() && gnome.is_some());
            let _ = self.world.on_window_disappeared(stale);
        }

        // The compositor bridge restarted with empty hidden/echo tracking (e.g. GNOME `disable()`
        // un-minimized all hidden windows). Clear local hidden/dispatch/echo/bg caches AND reset
        // any stale `Manageability::Clamped` metadata on `WorldState` (`R2-H3`).
        self.mac_parks.clear();
        self.mac_lifetimes.clear();
        self.hidden_handles.clear();
        self.pending_x11_hides.clear();
        self.x11_wal_retries.clear();
        self.gnome_retries.pending.clear();
        let prior = if kwin_refresh {
            std::mem::take(&mut self.kwin_wal_retries)
        } else if same_stream {
            std::mem::take(&mut self.gnome_retries.deadlines)
        } else {
            self.kwin_wal_retries.clear();
            self.gnome_retries.deadlines.clear();
            BTreeMap::new()
        };
        let retries = if kwin_refresh {
            &mut self.kwin_wal_retries
        } else {
            &mut self.gnome_retries.deadlines
        };
        for info in &live_windows {
            let handle = info.handle;
            let Some(&retry) = prior.get(&handle) else {
                continue;
            };
            self.handle_last_plan_id.remove(&handle);
            if info.is_minimized
                || !self.world.window_by_handle(handle).is_some_and(|key| {
                    let old = &self.world.windows()[key];
                    old.pid == info.pid && old.process_start_time == info.process_start_time
                })
            {
                continue;
            }
            // A refresh interrupts an outstanding attempt. Require fresh
            // authorization without granting a new budget to the same intent.
            retries.insert(
                handle,
                match retry {
                    StorageRetry::Dispatched => StorageRetry::Scheduled(self.now),
                    StorageRetry::FinalDispatched => StorageRetry::TimeoutScheduled(self.now),
                    other => other,
                },
            );
        }
        self.gnome_retries.restore.clear();
        self.unobserved_moves.clear();
        self.kwin_generation.clear();
        if self.enabled {
            // Hello invalidated the old show generation. Carry only fresh
            // positive ownership into the first visible solve after thaw.
            for (&handle, &evidence) in &self.gnome_retries.obligations {
                if evidence == GnomeRestore::Owned {
                    self.gnome_retries.restore.insert(handle, self.tx_gen);
                }
            }
        }
        self.gnome_retries.resume_shows = false;
        self.pending_native_shows.clear();
        self.reset_dispatch_state();
        self.bg_titles.clear();
        self.wal_seq = self.wal_seq.saturating_add(1);
        let wal_monitors = self.wal_monitor_entries();
        let now_ms = self.now.0 / 1_000;
        if self.sync_plan_execution {
            self.coordinator
                .prune_all_hidden(self.wal_seq, wal_monitors, now_ms);
        } else {
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::PruneAllHidden {
                    retain_gnome: selective_prune
                        .then(|| self.gnome_retries.obligations.keys().copied().collect()),
                    wal_seq: self.wal_seq,
                    monitors: wal_monitors,
                    now_ms,
                });
        }

        // Reconcile surviving windows and adopt any newly discovered windows.
        let mut newly_created = Vec::new();
        for info in live_windows {
            if info.is_xwayland {
                self.xwayland_handles.insert(info.handle);
            } else {
                self.xwayland_handles.remove(&info.handle);
            }
            if let Some(wk) = self.world.window_by_handle(info.handle) {
                if !info.title.is_empty() && self.world.windows()[wk].title != info.title {
                    self.world.set_window_title(wk, info.title.clone());
                    self.world
                        .set_window_title_hydration(wk, TitleHydrationState::Hydrated);
                }
                let cur_placement = self.world.windows()[wk].placement();
                // A snapshot can predate an in-flight request; only a confirmed
                // native minimize is positive evidence of completion.
                if info.is_minimized
                    && minimize_ownership_known
                    && self.world.windows()[wk].is_pending_native_minimize()
                {
                    self.world.clear_pending_transition(wk);
                }
                if info.is_minimized
                    && matches!(cur_placement, WindowPlacement::NativeMinimized { .. })
                {
                    continue;
                }
                if info.is_minimized && minimize_ownership_known {
                    let _ = self.world.set_window_placement(
                        wk,
                        WindowPlacement::NativeMinimized {
                            restore_to: restore_kind_for(cur_placement),
                        },
                        None,
                        MruPolicy::PreservePosition,
                    );
                } else if info.is_native_fullscreen
                    && !matches!(cur_placement, WindowPlacement::NativeFullscreen { .. })
                {
                    let cur_ws = self
                        .world
                        .window_workspace(wk)
                        .unwrap_or(self.world.global_focus().workspace);
                    let _ = self.world.set_window_placement(
                        wk,
                        WindowPlacement::NativeFullscreen {
                            workspace: cur_ws,
                            restore_to: restore_kind_for(cur_placement),
                        },
                        None,
                        MruPolicy::PreservePosition,
                    );
                } else if !info.is_native_fullscreen
                    && matches!(cur_placement, WindowPlacement::NativeFullscreen { .. })
                {
                    let cur_ws = self
                        .world
                        .window_workspace(wk)
                        .unwrap_or(self.world.global_focus().workspace);
                    self.restore_fullscreen(wk, cur_ws, MruPolicy::PreservePosition);
                } else if !info.is_minimized
                    && matches!(cur_placement, WindowPlacement::NativeMinimized { .. })
                {
                    // Reconcile windows unminimized while the bridge was disconnected (`R2-H3`).
                    let cur_ws = self
                        .world
                        .window_workspace(wk)
                        .unwrap_or(self.world.global_focus().workspace);
                    let restored = restored_placement_for(&self.world, wk, cur_ws);
                    let _ = self.world.set_window_placement(
                        wk,
                        restored,
                        None,
                        MruPolicy::PreservePosition,
                    );
                }
            } else {
                newly_created.push(info);
            }
        }
        // Adopt all newly discovered windows BEFORE emitting a SINGLE batched layout plan (`R2-H3`)!
        for info in newly_created {
            self.handle_window_created_inner(info, at, false, false);
        }

        self.sync_runtime_backend_config();
        if self.coordinator.kwin_receipts() {
            for entry in self.coordinator.current_recovery_entries() {
                if live_handles.contains(&entry.handle) {
                    self.pending_native_shows.insert(entry.handle, (0, 0));
                }
            }
        }
        if !self.enabled && !self.pending_native_shows.is_empty() {
            self.emit_enable_off_unhide_plan();
        } else if (same_stream || kwin_refresh) && self.enabled {
            self.invalidate_unobserved_moves();
            self.solve_layout(kwin_refresh, true);
        } else {
            self.resume_after_refresh();
        }
        self.publish_state_diff_events();
    }

    fn resume_after_refresh(&mut self) {
        if !self.enabled && self.async_gnome() && !self.gnome_retry_frozen() {
            self.dispatch_disable_handles(self.gnome_disable_handles(), false);
        } else {
            self.emit_layout_plan();
        }
    }

    fn cancel_gnome_disable(&mut self) {
        self.gnome_retries.refresh_deadline = None;
        if !self.gnome_retries.obligations.is_empty() {
            self.fence_gnome_hides();
            for (h, evidence) in std::mem::take(&mut self.gnome_retries.obligations) {
                if evidence == GnomeRestore::Owned && self.tracks_gnome_hide(h) {
                    self.gnome_retries.restore.insert(h, self.tx_gen);
                }
            }
        }
    }

    fn mac_without_display(&self) -> bool {
        self.profile == TargetProfile::MacOs
            && self
                .world
                .monitors()
                .values()
                .all(|m| m.is_virtual_fallback)
    }

    fn handle_monitor_topology_changed(&mut self, epoch: u64, monitors: Vec<MonitorInfo>) {
        let adopting = self.mac_without_display() && !monitors.is_empty();
        let renew_disabled = !self.enabled
            && epoch > self.topology_epoch
            && !monitors.is_empty()
            && !self.queued_mac_shows.is_empty();
        if self.profile == TargetProfile::MacOs {
            // The worker already incremented this epoch. Advancing again
            // would authorize stale writes across the next reconfiguration.
            if epoch < self.topology_epoch {
                return;
            }
            self.topology_epoch = epoch;
        } else {
            self.topology_epoch = self.topology_epoch.max(epoch).saturating_add(1);
        }
        self.abort_active_user_drag();
        let mut settings = build_core_settings(&self.config, &monitors);
        self.runtime_gaps.apply_to(&mut settings);
        let reset_clamps = settings.gaps != self.world.settings.gaps
            || settings.monitor_gaps != self.world.settings.monitor_gaps
            || self.world.monitor_order().len() != monitors.len()
            || self
                .world
                .monitor_order()
                .iter()
                .zip(&monitors)
                .any(|(&mk, new)| {
                    let old = &self.world.monitors()[mk].info;
                    old.id != new.id || old.scale_factor.to_bits() != new.scale_factor.to_bits()
                });
        self.world.settings = settings;
        self.world.sync_monitors(monitors);
        self.update_editor_monitors();
        if self.mac_without_display() {
            // An empty diff won't supersede a queued Stage A or focus packet.
            // Keep park ownership and rollback bookkeeping for in-flight WAL writes.
            self.reclaim_mac_shows();
            self.plan_id = self.plan_id.saturating_add(1);
            self.coordinator.mark_latest_plan_id(self.plan_id);
            self.pending_warp_pointer = None;
            // Keep bounded suppression of delayed AX focus hops from the last hide.
            self.reset_geometry_dispatch();
        } else if adopting {
            self.reset_dispatch_state();
        } else if reset_clamps {
            let cleared = self.geometry_fsm.clear_all_clamped();
            for h in cleared {
                if let Some(wk) = self.world.window_by_handle(h) {
                    self.world
                        .set_window_manageability(wk, Manageability::Managed);
                }
            }
            self.last_dispatched_rects.clear();
        }
        if renew_disabled {
            self.reclaim_mac_shows();
        }
        if (adopting || renew_disabled) && !self.enabled && !self.hidden_handles.is_empty() {
            let handles = self.take_disable_restore_handles();
            self.dispatch_disable_handles(handles, true);
        } else if !self.enabled && !self.pending_native_shows.is_empty() {
            // Old-epoch receipts can no longer release the restore journal.
            self.emit_enable_off_unhide_plan();
        } else {
            self.emit_layout_plan();
        }
        self.publish_state_diff_events();
    }

    fn handle_shutdown_requested(&mut self) {
        self.inline.cancel();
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
        self.handle_window_created_inner(info, at, true, true);
    }

    fn observe_process(&mut self, pid: u32, start: u64) -> bool {
        // Without a PID we cannot distinguish a launch from a reopened window.
        // A missing start time must neither erase known identity nor prove PID reuse.
        if pid == 0 {
            return false;
        }
        let Some(previous) = self.observed_processes.get_mut(&pid) else {
            self.observed_processes.insert(pid, start);
            return true;
        };
        let reused = *previous != 0 && start != 0 && *previous != start;
        if start != 0 {
            *previous = start;
        }
        reused
    }

    fn initial_window_target(&mut self, info: &WindowCreationInfo) -> InitialWindowTarget {
        let exact = self
            .config
            .window_launch
            .get(&info.app_id)
            .and_then(|titles| titles.get(&info.title));
        // Only a specific title rule may opt a classifier-approved float into placement.
        let eligible = (!info.is_floating_default || (info.is_rule_float && exact.is_some()))
            && !info.is_native_fullscreen
            && !info.is_minimized
            && !info.is_app_hidden
            && !self.hidden_handles.contains(&info.handle);
        let mut floating = info.is_floating_default;
        let window_workspace;
        let mut destination = None;
        if eligible && self.enabled && !self.read_only_daemon && !self.world.is_lock_frozen() {
            if let Some(rule) = exact {
                floating = match rule.layout {
                    WindowLaunchLayout::Default => info.is_floating_default,
                    WindowLaunchLayout::Tiling => false,
                    WindowLaunchLayout::Floating => true,
                };
                window_workspace = rule
                    .workspace
                    .as_deref()
                    .and_then(|name| LogicalWorkspaceName::parse(name).ok());
                destination = window_workspace.as_ref();
            } else if let Some(rule) = self.config.app_launch.get(&info.app_id) {
                floating = rule.floating;
                destination = rule.workspace.as_ref();
            }
        }
        let workspace = if let Some(name) = destination {
            let monitor = self.world.resolve_assigned_monitor_for_name(name);
            self.world.ensure_workspace_on_monitor(name, monitor)
        } else {
            self.world.workspace_for_new_window(info.frame)
        };
        InitialWindowTarget {
            workspace,
            floating,
            routed: destination.is_some(),
            eligible,
        }
    }

    /// Selects the tiling parent for a newly created window on `target_ws`.
    /// When `new-window-placement = 'focused'` (the default), prefers the
    /// currently focused tiling window's parent container so new windows join
    /// the active group (e.g. a nested accordion or tile split), falling back
    /// to `root` when nothing tiled is focused on `target_ws`. When set to
    /// `'root'`, always inserts at the workspace root.
    fn new_window_tiling_parent(
        &self,
        target_ws: WorkspaceKey,
        root: aero_core::ContainerKey,
    ) -> aero_core::ContainerKey {
        if matches!(
            self.config.new_window_placement,
            aero_config::NewWindowPlacementConfig::Root
        ) {
            return root;
        }
        let Some(focused_wk) = self.world.global_focus().window else {
            return root;
        };
        if self.world.window_workspace(focused_wk) != Some(target_ws) {
            return root;
        }
        match self.world.windows()[focused_wk].placement() {
            WindowPlacement::Tiling { parent } => {
                self.world.resolve_alive_container(parent).unwrap_or(root)
            }
            _ => root,
        }
    }

    fn initial_window_decision(&mut self, floating: bool) -> WindowDecision {
        let next_override = self.next_window_layout_override.take();
        if matches!(
            next_override,
            Some(aero_cli_args::LayoutDescription::Floating)
        ) || (next_override.is_none() && floating)
        {
            WindowDecision::Float
        } else {
            WindowDecision::Tile
        }
    }

    fn handle_window_created_inner(
        &mut self,
        info: WindowCreationInfo,
        at: SimInstant,
        emit_immediately: bool,
        interactive: bool,
    ) {
        if self
            .settings_editor
            .as_ref()
            .is_some_and(|editor| editor.owns(info.pid))
        {
            self.settings_window_handle = Some(info.handle);
            if interactive && info.pid > 0 {
                self.backend
                    .activate_settings_window(info.pid, Some(info.handle));
            }
            return;
        }
        let handle = info.handle;
        if info.is_xwayland {
            self.xwayland_handles.insert(handle);
        } else {
            self.xwayland_handles.remove(&handle);
        }
        if self.unmanageable_handles.contains_key(&handle) {
            return;
        }
        // Check lock-screen / proactive `closed_windows_cache` restoration first!
        // A handle-only cache cannot identify a new X11 resource.
        if !self.x11_lifetimes.contains_key(&handle)
            && self.world.try_restore_from_closed_windows_cache(handle)
        {
            self.observe_process(info.pid, info.process_start_time);
            if emit_immediately {
                self.emit_layout_plan();
                self.publish_state_diff_events();
            }
            return;
        }
        if self.world.window_by_handle(handle).is_some() {
            return;
        }

        self.insert_detected_window(info, at, interactive, emit_immediately);
    }

    fn initial_window_placement(
        &mut self,
        info: &WindowCreationInfo,
        target_ws: WorkspaceKey,
        floating: bool,
    ) -> Option<WindowPlacement> {
        let root = self.world.workspaces()[target_ws].root_tiling();
        let decision = self.initial_window_decision(floating);
        // Preserve orthogonal `base_decision` (`Float` vs `Tile`) so fullscreen/minimized floating
        // dialogs restore cleanly to `Floating` (`TDD.md §8.3`, `R2-H2`).
        let restore_to = if matches!(decision, WindowDecision::Float) {
            RestorePlacement::Floating
        } else {
            RestorePlacement::Tiling
        };
        let wayland_minimized = info.is_minimized
            && hide_method_for_profile(self.profile) == HideMethod::WaylandMinimize;
        let placement = if info.is_native_fullscreen && !wayland_minimized {
            WindowPlacement::NativeFullscreen {
                workspace: target_ws,
                restore_to,
            }
        } else if info.is_minimized {
            WindowPlacement::NativeMinimized { restore_to }
        } else if info.is_app_hidden {
            WindowPlacement::NativeHiddenApp {
                workspace: target_ws,
                restore_to,
            }
        } else {
            match decision {
                WindowDecision::Ignore => return None,
                WindowDecision::Popup => WindowPlacement::Popup,
                WindowDecision::Float => WindowPlacement::Floating {
                    workspace: target_ws,
                },
                WindowDecision::Tile => WindowPlacement::Tiling {
                    parent: self.new_window_tiling_parent(target_ws, root),
                },
                WindowDecision::Fullscreen => WindowPlacement::NativeFullscreen {
                    workspace: target_ws,
                    restore_to,
                },
            }
        };

        Some(placement)
    }

    fn insert_detected_window(
        &mut self,
        info: WindowCreationInfo,
        at: SimInstant,
        interactive: bool,
        emit_immediately: bool,
    ) {
        let InitialWindowTarget {
            workspace: target_ws,
            floating,
            routed,
            eligible,
        } = self.initial_window_target(&info);
        let is_adoption = !interactive || !self.launch_placement_ready || self.during_startup;
        let interactive_launch = !is_adoption && eligible;
        let Some(placement) = self.initial_window_placement(&info, target_ws, floating) else {
            return;
        };
        let handle = info.handle;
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
        let prev = self.world.global_focus();
        let Some(wk) = self
            .world
            .insert_window(spec, placement, !info.is_app_hidden)
        else {
            return;
        };
        // Adoption always establishes an existing process. Interactive windows
        // count only once eligible, even if no rule is configured yet.
        // Only a live interactive launch of a fresh process switches the active workspace.
        let first_process_window =
            (is_adoption || eligible) && self.observe_process(info.pid, info.process_start_time);
        // On Windows, Electron/Chromium and tray apps (e.g. Antigravity, Signal, Discord) keep
        // their main process PID alive after closing windows and reuse it for newly created
        // windows. Any interactive `WindowCreated` routed by an App Rule should follow focus
        // to the destination workspace.
        let follow_routed_launch = first_process_window || self.profile == TargetProfile::Windows;
        if interactive_launch
            && follow_routed_launch
            && routed
            && prev.workspace != target_ws
            && self.world.focus_window(wk, false)
        {
            self.gnome_retries.pointer_generation += 1;
            self.queue_platform_focus_hooks(
                prev.window,
                self.world.workspaces()[prev.workspace].monitor(),
            );
        }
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
        if emit_immediately {
            self.emit_layout_plan();
            self.publish_state_diff_events();
        }
    }

    fn remove_handle_bookkeeping(&mut self, handle: PlatformWindowHandle, snapshot_prune: bool) {
        if self
            .active_user_drag
            .as_ref()
            .is_some_and(|d| d.handle == handle)
        {
            self.active_user_drag = None;
        }
        self.bg_geometry.remove(&handle);
        self.kwin_generation.remove(&handle);
        self.unobserved_moves.remove(&handle);
        self.bg_titles.remove(&handle);
        self.hidden_handles.remove(&handle);
        self.xwayland_handles.remove(&handle);
        self.last_dispatched_rects.remove(&handle);
        self.last_dispatched_floating.remove(&handle);
        self.unmanageable_handles.remove(&handle);
        self.geometry_fsm.remove_handle(handle);
        self.mac_geometry_generation.remove(&handle);
        self.mac_lifetimes.remove(&handle);
        if snapshot_prune {
            // Leave the recovery entry for the snapshot's serialized prune.
            self.forget_gnome_intent(handle);
        } else {
            self.forget_non_corner(handle);
        }

        if let Some(wk) = self.world.window_by_handle(handle) {
            let wid = self.world.windows()[wk].id;
            self.fired_window_callbacks.remove(&wid);
        }
    }

    fn forget_non_corner(&mut self, handle: PlatformWindowHandle) {
        self.take_mac_show(handle);
        let retiring = !self.enabled && self.gnome_retries.obligations.contains_key(&handle);
        let frozen = self.enabled
            && self.async_gnome()
            && self.gnome_retry_frozen()
            && self.tracks_gnome_hide(handle);
        self.forget_gnome_intent(handle);
        self.x11_handoffs.blocked_hides.remove(&handle);
        self.x11_wal_retries.remove(&handle);
        self.kwin_wal_retries.remove(&handle);
        self.mac_parks.remove(&handle);
        self.pending_x11_hides.remove(&handle);
        self.pending_native_shows.remove(&handle);
        if retiring || frozen {
            // Fence the whole packet and retire this client in FIFO order.
            // Removing it in memory first could leave a stale last WAL entry.
            self.fence_gnome_hides();
            let keep = if frozen {
                // Enabled sessions may own siblings outside the most recent
                // snapshot. Lock already fenced Stage B; retire only this ID.
                self.coordinator
                    .current_recovery_entries()
                    .into_iter()
                    .map(|entry| entry.handle)
                    .filter(|&h| h != handle)
                    .collect()
            } else {
                self.gnome_retries.obligations.keys().copied().collect()
            };
            self.wal_seq = self.wal_seq.saturating_add(1);
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::PruneAllHidden {
                    retain_gnome: Some(keep),
                    wal_seq: self.wal_seq,
                    monitors: self.wal_monitor_entries(),
                    now_ms: self.now.0 / 1000,
                });
            self.resume_after_refresh();
        } else if (self.enabled || !self.async_gnome())
            && !self.coordinator.kwin_receipts()
            && !matches!(self.profile, TargetProfile::MacOs | TargetProfile::LinuxX11)
        {
            // Disabled GNOME snapshot cleanup instead lets the serialized
            // selective prune retire missing clients from memory and disk.
            self.coordinator.forget_handle(handle);
        }
    }

    fn handle_x11_minimized(
        &mut self,
        handle: PlatformWindowHandle,
        previous: [u32; 4],
        lifetime: [u32; 4],
        at: SimInstant,
    ) {
        if lifetime == previous
            || lifetime == [0; 4]
            || previous == [0; 4]
            || self.x11_lifetimes.get(&handle) != Some(&previous)
        {
            return;
        }
        self.advance_now(at);
        self.x11_lifetimes.insert(handle, lifetime);
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        let win = &self.world.windows()[wk];
        let retirement = X11Retirement {
            handle,
            previous,
            pid: win.pid,
            start: win.process_start_time,
            done: Arc::default(),
            deadline: self.now.plus_millis(100),
            retries: 0,
        };
        self.cancel_x11_activation(win.id);
        self.dispatch_x11_retirement(&retirement);
        if self.x11_handoffs.retirements.len() < MAX_X11_RETIREMENT_RETRIES
            && !retirement.done.load(Ordering::Acquire)
        {
            *self.x11_handoffs.outstanding.entry(handle).or_default() += 1;
            self.x11_handoffs.retirements.push_back(retirement);
        }
        self.hidden_handles.remove(&handle);
        self.handle_last_plan_id.remove(&handle);
        self.forget_non_corner(handle);
        self.handle_window_state_changed(handle, None, Some(true), None);
    }

    fn dispatch_x11_retirement(&mut self, r: &X11Retirement) {
        self.wal_seq = self.wal_seq.saturating_add(1);
        let receipt = crate::coordinator::RetirementReceipt {
            lifetime: Some(r.previous),
            handle: r.handle,
            pid: r.pid,
            start: r.start,
            wal_seq: self.wal_seq,
            monitors: self.wal_monitor_entries(),
            now_ms: self.now.0 / 1000,
        };
        if self.sync_plan_execution {
            self.coordinator.retire(receipt, Some(&r.done));
        } else {
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::RetireX11(
                    receipt,
                    Arc::clone(&r.done),
                ));
        }
    }

    fn retry_x11_retirements(&mut self) -> bool {
        // Bound per-turn work even when a stalled coordinator drops a whole burst.
        for _ in 0..self.x11_handoffs.retirements.len().min(16) {
            let Some(mut retry) = self.x11_handoffs.retirements.pop_front() else {
                break;
            };
            if retry.retries < 2
                && retry.deadline <= self.now
                && !retry.done.load(Ordering::Acquire)
            {
                self.dispatch_x11_retirement(&retry);
                retry.retries += 1;
                retry.deadline = self.now.plus_millis(500);
            }
            // No new worker can acquire this receipt after the final dispatch.
            // Losing the last worker releases only the scheduling hold, never
            // the journal entry: the ordinary WAL gate still checks identity.
            let finished = retry.retries == 2 && Arc::strong_count(&retry.done) == 1;
            if !retry.done.load(Ordering::Acquire) && !finished {
                self.x11_handoffs.retirements.push_back(retry);
                continue;
            }
            let counts = &mut self.x11_handoffs.outstanding;
            if let Some(count) = counts.get_mut(&retry.handle) {
                *count -= 1;
                if *count == 0 {
                    counts.remove(&retry.handle);
                }
            }
        }
        if self.world.is_lock_frozen() {
            return false;
        }
        let mut released = false;
        self.x11_handoffs.blocked_hides.retain(|handle, token| {
            if self.x11_lifetimes.get(handle) != Some(token) {
                return false;
            }
            let waiting = self.x11_handoffs.outstanding.contains_key(handle);
            released |= !waiting;
            waiting
        });
        released
    }

    fn confirm_managed_destroy(&mut self, handle: PlatformWindowHandle) {
        let kwin = self.coordinator.kwin_receipts();
        if !kwin && !matches!(self.profile, TargetProfile::MacOs | TargetProfile::LinuxX11) {
            return;
        }
        // The first hide may still be staging; conversely WindowGone can
        // already have removed the model node for this monotonic handle.
        let identity = self
            .world
            .window_by_handle(handle)
            .map(|wk| {
                let win = &self.world.windows()[wk];
                (win.pid, win.process_start_time)
            })
            .or_else(|| {
                kwin.then(|| self.coordinator.kwin_identity(handle))
                    .flatten()
            });
        let Some((pid, start)) = identity else {
            return;
        };
        self.wal_seq = self.wal_seq.saturating_add(1);
        let receipt = crate::coordinator::RetirementReceipt {
            lifetime: self.x11_lifetimes.get(&handle).copied(),
            handle,
            pid,
            start,
            wal_seq: self.wal_seq,
            monitors: self.wal_monitor_entries(),
            now_ms: self.now.0 / 1000,
        };
        if self.sync_plan_execution {
            self.coordinator.confirm_destroy(receipt);
        } else {
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::ConfirmDestroy(receipt));
        }
    }

    fn handle_window_destroyed(&mut self, handle: PlatformWindowHandle) {
        if self.settings_window_handle == Some(handle) {
            self.settings_window_handle = None;
        }
        if self.profile == TargetProfile::LinuxX11 {
            if self.pending_x11_hides.contains_key(&handle)
                && self.handle_last_plan_id.get(&handle) == Some(&self.plan_id)
            {
                self.fence_x11_hides();
            }
            if let Some(wk) = self.world.window_by_handle(handle) {
                let id = self.world.windows()[wk].id;
                self.cancel_x11_activation(id);
            }
        }
        self.remove_handle_bookkeeping(handle, false);
        if self.world.on_window_disappeared(handle) {
            self.emit_layout_plan();
            self.publish_state_diff_events();
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_window_remapped(
        &mut self,
        old_handle: PlatformWindowHandle,
        new_handle: PlatformWindowHandle,
    ) {
        if self
            .world
            .remap_window_handle(old_handle, new_handle)
            .is_none()
        {
            return;
        }
        // The old packet precedes the WAL remap in the coordinator FIFO. Move
        // its unclaimed park with the tab, then solve after queuing the remap.
        let queued = self.take_mac_show(old_handle);
        let renew_mac = queued.is_some();
        let was_hidden = self.hidden_handles.remove(&old_handle) || renew_mac;
        self.take_mac_show(new_handle);
        if self.gnome_retries.obligations.remove(&old_handle).is_some()
            && self.world.window_by_handle(new_handle).is_some_and(|wk| {
                let win = &self.world.windows()[wk];
                self.coordinator
                    .tracks_wayland_hide(old_handle, win.pid, win.process_start_time)
            })
        {
            self.fence_gnome_hides();
            self.gnome_retries
                .obligations
                .insert(new_handle, GnomeRestore::Uncertain);
            if !self.enabled {
                self.resume_after_refresh();
            }
        }
        let renew_gnome = self.gnome_retries.pending.contains_key(&old_handle);
        if renew_gnome {
            self.interrupt_gnome_hides(Some(old_handle));
            self.gnome_retries
                .pending
                .insert(new_handle, PendingGnomeHide::Interrupted);
        }
        self.mac_parks.remove(&new_handle);
        if let Some(mut park) = self.mac_parks.remove(&old_handle).or(queued) {
            park.op.handle = new_handle;
            self.mac_parks.insert(new_handle, park);
        }
        self.pending_x11_hides.remove(&old_handle);
        self.x11_wal_retries.remove(&old_handle);
        self.x11_wal_retries.remove(&new_handle);
        self.kwin_wal_retries.remove(&old_handle);
        self.kwin_wal_retries.remove(&new_handle);
        if self.async_gnome() {
            self.gnome_retries.deadlines.remove(&old_handle);
            self.gnome_retries.deadlines.remove(&new_handle);
            self.handle_last_plan_id.remove(&old_handle);
            self.handle_last_plan_id.remove(&new_handle);
            if let Some(generation) = self.gnome_retries.restore.remove(&old_handle) {
                self.gnome_retries.restore.insert(new_handle, generation);
            }
        }
        self.pending_x11_hides.remove(&new_handle);
        self.pending_native_shows.remove(&old_handle);
        self.pending_native_shows.remove(&new_handle);
        if was_hidden {
            self.hidden_handles.insert(new_handle);
        }
        if self.xwayland_handles.remove(&old_handle) {
            self.xwayland_handles.insert(new_handle);
        }
        self.unobserved_moves.remove(&new_handle);
        self.kwin_generation.remove(&new_handle);
        self.kwin_generation.remove(&old_handle);
        if self.unobserved_moves.remove(&old_handle) {
            self.unobserved_moves.insert(new_handle);
        }
        if let Some(rect) = self.last_dispatched_rects.remove(&old_handle) {
            self.last_dispatched_rects.insert(new_handle, rect);
        }
        if let Some(floating) = self.last_dispatched_floating.remove(&old_handle) {
            self.last_dispatched_floating.insert(new_handle, floating);
        }
        if renew_mac {
            // Superseding the packet also cancels focus, possibly for a sibling.
            self.last_dispatched_focus = None;
        } else if self.last_dispatched_focus == Some(old_handle) {
            self.last_dispatched_focus = Some(new_handle);
        }
        if self.last_observed_native_focus == Some(old_handle) {
            self.last_observed_native_focus = Some(new_handle);
        }
        self.geometry_fsm.remap_handle(old_handle, new_handle);
        self.mac_geometry_generation.remove(&old_handle);
        if let Some(lifetime) = self.mac_lifetimes.remove(&old_handle) {
            self.mac_lifetimes.insert(new_handle, lifetime);
        }
        self.mac_geometry_generation.remove(&new_handle);
        self.focus_fsm.remap_handle(old_handle, new_handle);
        if let Some(pid) = self.handle_last_plan_id.remove(&old_handle) {
            self.handle_last_plan_id.insert(new_handle, pid);
        }
        for handles in self.plan_hidden_handles.values_mut() {
            for h in handles {
                if *h == old_handle {
                    *h = new_handle;
                }
            }
        }
        if let Some(g) = self.bg_geometry.remove(&old_handle) {
            self.bg_geometry.insert(new_handle, g);
        }
        if let Some(t) = self.bg_titles.remove(&old_handle) {
            self.bg_titles.insert(new_handle, t);
        }
        if let Some(reason) = self.unmanageable_handles.remove(&old_handle) {
            self.unmanageable_handles.insert(new_handle, reason);
        }
        if self.lock_frozen_handles.remove(&old_handle) {
            self.lock_frozen_handles.insert(new_handle);
        }
        if let Some(drag) = self.active_user_drag.as_mut()
            && drag.handle == old_handle
        {
            drag.handle = new_handle;
        }
        if let Some(rpc) = self.active_tx.as_mut().and_then(|tx| tx.suspended.as_mut()) {
            match &mut rpc.kind {
                PendingRpcKind::DebugWindow { handle }
                | PendingRpcKind::SetNativeWindowState { handle, .. }
                    if *handle == old_handle =>
                {
                    *handle = new_handle;
                }
                PendingRpcKind::FetchTitlesThenResume {
                    requested_handles, ..
                } => {
                    for h in requested_handles {
                        if *h == old_handle {
                            *h = new_handle;
                        }
                    }
                }
                _ => {}
            }
        }
        // Off-Brain serialized WAL update (`C5`): zero synchronous disk I/O on Brain thread!
        let monitors = self.wal_monitor_entries();
        let now_ms = self.now.0 / 1_000;
        if was_hidden {
            self.wal_seq = self.wal_seq.saturating_add(1);
        }
        let wal_seq = self.wal_seq;
        let watermark_plan_id = self.plan_id;
        if self.sync_plan_execution {
            self.coordinator.remap_handle_sync(
                watermark_plan_id,
                old_handle,
                new_handle,
                wal_seq,
                monitors,
                now_ms,
            );
        } else {
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::RemapHandle(PendingWalRemap {
                    watermark_plan_id,
                    old_handle,
                    new_handle,
                    wal_seq,
                    monitors,
                    now_ms,
                }));
        }
        if renew_mac && !self.enabled {
            self.emit_enable_off_unhide_plan();
        } else if renew_gnome || renew_mac {
            self.emit_layout_plan();
        }
        self.sync_ewmh_desktops();
    }

    fn handle_window_focused(
        &mut self,
        handle: Option<PlatformWindowHandle>,
        explicit_user_click: bool,
        at: SimInstant,
    ) {
        self.last_observed_native_focus = handle;
        // 250ms click-intent grace handles fast trackpad taps where MouseUp arrived before
        // AXFocusedWindowChanged, while preserving `suppress_from_hiding` for hidden apps (`H4`).
        let recent_click_for_visible = handle.is_some_and(|h| !self.hidden_handles.contains(&h))
            && (self.left_mouse_down
                || self
                    .last_left_mouse_down_at
                    .is_some_and(|t| at.0.saturating_sub(t.0) <= CLICK_INTENT_GRACE_US));
        let effective_click = explicit_user_click || recent_click_for_visible;
        if effective_click {
            self.auto_unlock_on_live_activity();
        }
        // `tx_focus_guard`: absorb unsolicited OS focus events while a Lane-2 transaction is
        // suspended on an async RPC (never blocking explicit user clicks, `TDD.md §6.2.2`).
        let tx_suspended = self
            .active_tx
            .as_ref()
            .is_some_and(|tx| tx.suspended.is_some());
        if tx_suspended && !effective_click {
            return;
        }
        if self
            .focus_fsm
            .should_absorb_os_focus(handle, effective_click, at)
        {
            return;
        }
        if self.mac_move.is_some_and(|m| Some(m.handle) != handle) {
            self.flush_mac_frame();
            self.mac_move = None;
        }
        let released = self.geometry_fsm.release_user_manipulating_except(handle);
        if !released.is_empty() {
            // Clear stale `left_mouse_down` if a prior `LeftMouseUp` was dropped (`H1`).
            self.left_mouse_down = false;
            self.option_press = None;
        }
        for rel_h in released {
            if self
                .active_user_drag
                .as_ref()
                .is_some_and(|d| d.handle == rel_h)
            {
                self.active_user_drag = None;
            }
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
            if effective_click || prev_focus != Some(wk) {
                self.gnome_retries.pointer_generation += 1;
            }
            self.last_dispatched_focus = Some(h);
            self.queue_platform_focus_hooks(prev_focus, prev_mon);
            self.emit_layout_plan();
            self.publish_state_diff_events();
        }
    }

    fn queue_platform_focus_hooks(
        &mut self,
        prev_focus: Option<WindowKey>,
        prev_mon: aero_core::MonitorKey,
    ) {
        let new_focus = self.world.global_focus().window;
        let new_mon = self.world.workspaces()[self.world.global_focus().workspace].monitor();
        if self.enabled && !self.read_only_daemon {
            if prev_mon != new_mon
                && !matches!(self.config.on_focused_monitor_changed, Shell::Empty)
            {
                self.lane2_tx_queue.push_back(QueuedTransaction {
                    hotkey_at: None,
                    hotkey_epoch: None,
                    origin: TransactionOrigin::Internal,
                    shell: self.config.on_focused_monitor_changed.clone(),
                    anchor_window: None,
                    anchor_workspace: None,
                });
            }
            if prev_focus != new_focus && !matches!(self.config.on_focus_changed, Shell::Empty) {
                self.lane2_tx_queue.push_back(QueuedTransaction {
                    hotkey_at: None,
                    hotkey_epoch: None,
                    origin: TransactionOrigin::Internal,
                    shell: self.config.on_focus_changed.clone(),
                    anchor_window: None,
                    anchor_workspace: None,
                });
            }
        }
    }

    pub(super) fn dispatch_or_defer_native_window_state(
        &mut self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) {
        let lifetime = self.x11_lifetimes.get(&handle).copied();
        if self.sync_plan_execution {
            self.backend
                .set_native_state_with_lifetime(token, handle, op, lifetime);
        } else {
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::SetNativeWindowState {
                    lifetime,
                    token,
                    handle,
                    op,
                });
        }
    }

    #[allow(clippy::too_many_lines)]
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

        if is_native_fullscreen == Some(true)
            || is_minimized == Some(true)
            || is_app_hidden == Some(true)
        {
            self.take_mac_show(handle);
        }
        if is_native_fullscreen == Some(true) {
            // Idempotent when already `NativeFullscreen` (prevents follow-up OS event from
            // clobbering `restore_to` after `RpcResult`, `C1`).
            if !matches!(cur_placement, WindowPlacement::NativeFullscreen { .. }) {
                self.abort_user_drag_for_handle(handle);
                // On X11 (no native Spaces), a hidden window entering fullscreen on an inactive
                // workspace MUST remain in `hidden_handles` and WAL (`v0.4.0 C1`).
                let drop_hidden = !self.native_fullscreen_is_wm_managed()
                    || self.world.is_workspace_visible(cur_ws);
                if drop_hidden && self.hidden_handles.remove(&handle) {
                    self.forget_non_corner(handle);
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
            self.pending_native_shows.remove(&handle);
            if !matches!(cur_placement, WindowPlacement::NativeMinimized { .. }) {
                self.abort_user_drag_for_handle(handle);
                if self.hidden_handles.remove(&handle)
                    || self.gnome_retries.obligations.contains_key(&handle)
                    || self.gnome_retries.restore.contains_key(&handle)
                {
                    self.forget_non_corner(handle);
                }
                self.last_dispatched_rects.remove(&handle);
                self.last_dispatched_floating.remove(&handle);
                self.geometry_fsm.remove_handle(handle);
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
                self.abort_user_drag_for_handle(handle);
                if self.hidden_handles.remove(&handle) {
                    self.forget_non_corner(handle);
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
            self.restore_fullscreen(wk, cur_ws, MruPolicy::PromoteToFront);
        } else if is_minimized == Some(false)
            && matches!(cur_placement, WindowPlacement::NativeMinimized { .. })
        {
            self.last_dispatched_rects.remove(&handle);
            self.last_dispatched_floating.remove(&handle);
            if !self.hidden_handles.contains(&handle) {
                self.geometry_fsm.remove_handle(handle);
            }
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

    fn handle_pointer_moved(&mut self, point: Point, hit: PointerHit, at: SimInstant) {
        self.last_pointer_pos = Some(point);
        if !self.enabled
            || self.read_only_daemon
            || !self.config.focus_follows_mouse.enabled
            || self.left_mouse_down
            || self.geometry_fsm.has_any_user_manipulating()
            || self.active_tx.is_some()
        {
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
        let target = match hit {
            PointerHit::NonWindowUi => None,
            PointerHit::OsWindow(hit_handle) => {
                // Suppress FFM if OS hit-test landed on an unmanaged overlay (Raycast/Spotlight/menu/dialog, `C4`).
                // Check `is_workspace_visible` so overhanging floating windows straddling two monitors work (`L2`).
                self.world.window_by_handle(hit_handle).filter(|&wk| {
                    self.world
                        .window_workspace(wk)
                        .is_some_and(|w_ws| self.world.is_workspace_visible(w_ws))
                        && self.world.windows()[wk].is_focusable_inhabited()
                        && !matches!(
                            self.world.windows()[wk].placement(),
                            WindowPlacement::NativeFullscreen { .. }
                        )
                })
            }
            PointerHit::Unknown => self
                .world
                .find_visible_window_at_point(ws, point, true, false),
        };
        let Some(wk) = target else {
            return;
        };
        let prev_focus = self.world.global_focus().window;
        let prev_mon = self.world.workspaces()[self.world.global_focus().workspace].monitor();
        if prev_focus != Some(wk) && self.world.focus_window(wk, false) {
            let new_focus = self.world.global_focus().window;
            let new_mon = self.world.workspaces()[self.world.global_focus().workspace].monitor();
            if prev_mon != new_mon
                && !matches!(self.config.on_focused_monitor_changed, Shell::Empty)
            {
                self.lane2_tx_queue.push_back(QueuedTransaction {
                    hotkey_at: None,
                    hotkey_epoch: None,
                    origin: TransactionOrigin::Internal,
                    shell: self.config.on_focused_monitor_changed.clone(),
                    anchor_window: None,
                    anchor_workspace: None,
                });
            }
            if prev_focus != new_focus && !matches!(self.config.on_focus_changed, Shell::Empty) {
                self.lane2_tx_queue.push_back(QueuedTransaction {
                    hotkey_at: None,
                    hotkey_epoch: None,
                    origin: TransactionOrigin::Internal,
                    shell: self.config.on_focus_changed.clone(),
                    anchor_window: None,
                    anchor_workspace: None,
                });
            }
            self.emit_layout_plan();
            self.publish_state_diff_events();
        }
    }

    fn mac_press(&self, press: Point, alt: bool) -> Option<MacMove> {
        if self.profile != TargetProfile::MacOs || self.active_tx.is_some() {
            return None;
        }
        let window = self.world.global_focus().window?;
        let win = &self.world.windows()[window];
        let handle = win.platform_handle()?;
        let start = self
            .geometry_fsm
            .clamped_observed_rect(handle)
            .or_else(|| match win.placement() {
                WindowPlacement::Floating { .. } => win.floating_rect,
                _ => win.last_physical_rect,
            })?;
        (self.can_drag(window)
            && start.contains_point(press)
            && !self.hidden_handles.contains(&handle))
        .then_some(MacMove {
            window,
            handle,
            start,
            press,
            alt,
            generation: self.tx_gen,
            release: None,
            first_frame_at: None,
            frame: None,
        })
    }

    fn flush_mac_frame(&mut self) {
        if let Some(m) = &mut self.mac_move
            && let Some((frame, at)) = m.frame.take()
            && self.world.window_by_handle(m.handle) == Some(m.window)
            && m.generation == self.tx_gen
        {
            self.bg_geometry.entry(m.handle).or_insert(GeometrySample {
                rect: frame,
                down: false,
                at,
                generation: m.generation,
                before_mac_show: false,
            });
        }
    }

    fn observe_mac_move(
        &mut self,
        handle: PlatformWindowHandle,
        rect: Rect,
        at: SimInstant,
    ) -> bool {
        let Some(mut m) = self.mac_move else {
            return false;
        };
        if m.handle != handle || self.last_left_mouse_down_at.is_none_or(|down| at < down) {
            return false;
        }
        if self.active_user_drag.is_some()
            || self.world.global_focus().window != Some(m.window)
            || self.world.window_by_handle(handle) != Some(m.window)
            || m.generation != self.tx_gen
            || !self.can_drag(m.window)
            || self.hidden_handles.contains(&handle)
            || rect.width != m.start.width
            || rect.height != m.start.height
        {
            self.mac_move = None;
            return false;
        }
        let dx = rect.x.saturating_sub(m.start.x);
        let dy = rect.y.saturating_sub(m.start.y);
        if m.frame.is_some_and(|(_, previous)| at < previous) {
            return true;
        }
        if dx.unsigned_abs().max(dy.unsigned_abs()) < 5 {
            if m.frame.is_some() {
                self.mac_move = None;
            }
            return false;
        }
        // Lane 1 may deliver a late release before the next deadline sweep.
        let first = *m.first_frame_at.get_or_insert(at);
        if self.now.0.saturating_sub(first.0) > CLICK_INTENT_GRACE_US {
            self.mac_move = None;
            self.option_press = None;
            return false;
        }
        let Some((point, up)) = m.release else {
            m.frame = Some((rect, at));
            self.mac_move = Some(m);
            return true;
        };
        self.mac_move = None;
        if up.0.abs_diff(at.0) > CLICK_INTENT_GRACE_US
            || self.now.0.saturating_sub(up.0) > CLICK_INTENT_GRACE_US
            || point.x.saturating_sub(m.press.x).abs_diff(dx) > 4
            || point.y.saturating_sub(m.press.y).abs_diff(dy) > 4
        {
            return false;
        }
        let tol = self.tolerance_for_handle(Some(handle));
        if !matches!(
            self.geometry_fsm
                .on_geometry_observed(handle, rect, true, true, tol, at),
            GeometryObservationAction::EnterUserDrag
        ) {
            return false;
        }
        self.option_press = m.alt.then_some(m.press);
        self.begin_user_drag_tracking(handle, Some(rect), Some(m.start));
        let _ = self.geometry_fsm.finish_user_manipulating(handle, rect);
        self.commit_user_drag(handle, rect, Some(point), false);
        true
    }

    fn handle_left_mouse_down(&mut self, point: Point, alt: bool, at: SimInstant) {
        if self.last_left_mouse_down_at.is_some_and(|last| last > at)
            || self.last_left_mouse_up_at.is_some_and(|last| last > at)
        {
            return;
        }
        self.flush_mac_frame();
        // A fresh press supersedes a gesture whose release was lost.
        self.abort_active_user_drag();
        self.option_press =
            (alt && self.enabled && !self.read_only_daemon && !self.world.is_lock_frozen())
                .then_some(point);
        self.last_pointer_pos = Some(point);
        self.left_mouse_down = true;
        self.last_left_mouse_down_at = Some(at);
        self.mac_move = self.mac_press(point, alt);
    }

    fn promote_queued_drag(&mut self, at: SimInstant) {
        // If a drag sample is still queued in `bg_geometry` (same-batch or suspended-tx delivery
        // before `drain_background`, `H1`), promote it into `active_user_drag` immediately so
        // `LeftMouseUp` commits it cleanly instead of letting `drain_background` wedge `UserManipulating`!
        if self.active_user_drag.is_none() {
            let focused_handle = self
                .world
                .global_focus()
                .window
                .and_then(|wk| self.world.windows()[wk].platform_handle());
            if let Some(fh) = focused_handle
                && self.bg_geometry.get(&fh).is_some_and(|sample| {
                    sample.down
                        && sample.at <= at
                        && self
                            .last_left_mouse_down_at
                            .is_none_or(|press| sample.at >= press)
                        && !self.ignore_queued_mac_geometry(fh, sample.before_mac_show, true)
                })
                && let Some(sample) = self.bg_geometry.remove(&fh)
            {
                self.advance_now(sample.at);
                let tol = self.tolerance_for_handle(Some(fh));
                let baseline = self.geometry_fsm.clamped_observed_rect(fh);
                if matches!(
                    self.geometry_fsm.on_geometry_observed(
                        fh,
                        sample.rect,
                        true,
                        true,
                        tol,
                        sample.at
                    ),
                    GeometryObservationAction::EnterUserDrag
                ) {
                    self.begin_user_drag_tracking(fh, Some(sample.rect), baseline);
                }
            }
        }
    }

    fn handle_left_mouse_up(&mut self, point: Point, at: SimInstant) {
        self.last_pointer_pos = Some(point);
        self.left_mouse_down = false;
        self.last_left_mouse_up_at = Some(at);
        self.promote_queued_drag(at);

        // Flush any queued `bg_geometry` for the actively dragged window first (`C1`).
        if let Some(drag_handle) = self.active_user_drag.as_ref().map(|d| d.handle) {
            if let Some(sample) = self
                .bg_geometry
                .get(&drag_handle)
                .copied()
                .filter(|sample| sample.at <= at)
            {
                self.bg_geometry.remove(&drag_handle);
                self.advance_now(sample.at);
                if let Some(drag) = self.active_user_drag.as_mut()
                    && self
                        .last_left_mouse_down_at
                        .is_none_or(|press| sample.at >= press)
                {
                    drag.last_observed_rect = sample.rect;
                }
            }
            let final_rect = self
                .active_user_drag
                .as_ref()
                .map_or_else(Rect::default, |d| d.last_observed_rect);
            let _ = self
                .geometry_fsm
                .finish_user_manipulating(drag_handle, final_rect);
            self.commit_user_drag(drag_handle, final_rect, Some(point), false);
            return;
        }

        if let Some(m) = &mut self.mac_move {
            if m.release.is_none()
                && m.generation == self.tx_gen
                && m.press.x.abs_diff(point.x).max(m.press.y.abs_diff(point.y)) >= 5
            {
                m.release = Some((point, at));
                self.flush_mac_frame();
                return;
            }
            self.flush_mac_frame();
            self.mac_move = None;
        }
        // Empty-monitor desktop click (`GlobalObserver.swift:65-70`, Review #2 `H4`): clicking
        // inside an inactive monitor's `work_area` where no managed window lies activates that
        // monitor's `visible_workspace`.
        if !self.enabled || self.read_only_daemon || self.active_tx.is_some() {
            return;
        }
        let Some(clicked_mk) = monitor_at_point(&self.world, point) else {
            return;
        };
        let mon = &self.world.monitors()[clicked_mk];
        if !mon.info.work_area.contains_point(point) {
            return;
        }
        let clicked_ws = mon.visible_workspace();
        if clicked_ws == self.world.global_focus().workspace {
            return;
        }
        if self
            .world
            .find_visible_window_at_point(clicked_ws, point, true, false)
            .is_none()
        {
            let ws_name = self.world.workspaces()[clicked_ws].name.clone();
            let _ = self.world.cmd_workspace(&ws_name);
            self.emit_layout_plan();
            self.publish_state_diff_events();
        }
    }

    fn activate_settings(&mut self, request: ClientRequest, read_only: bool) -> ServerAnswer {
        if !read_only
            && request.stdin.is_empty()
            && request.window_id.into_option().is_none()
            && request.workspace.into_option().is_none()
            && let Some(editor) = &self.settings_editor
            && let Some(snapshot) = self.settings_snapshot(None)
            && editor.show(snapshot)
        {
            let pid = editor.pid();
            if pid > 0 {
                self.backend
                    .activate_settings_window(pid, self.settings_window_handle);
            }
            if self.profile == TargetProfile::MacOs {
                self.sync_tray_state();
            }
            ServerAnswer::ok("", &self.server_version_and_hash)
        } else {
            ServerAnswer::fail(
                "Settings unavailable in this session",
                &self.server_version_and_hash,
            )
        }
    }

    fn editor_monitors(&self) -> Vec<crate::desktop::MonitorSnap> {
        self.world
            .monitor_order()
            .iter()
            .map(|&mk| &self.world.monitors()[mk])
            .filter(|mon| !mon.is_virtual_fallback && mon.info.id != "wayland-bootstrap-0")
            .enumerate()
            .map(|(idx, mon)| crate::desktop::MonitorSnap {
                output_id: mon.info.preference_id().map(str::to_owned),
                index: idx + 1,
                name: mon.info.name.clone(),
                is_primary: mon.info.is_primary,
            })
            .collect()
    }

    fn update_editor_monitors(&self) {
        if let Some(editor) = &self.settings_editor {
            editor.update_monitors(self.editor_monitors());
        }
    }

    #[must_use]
    pub fn settings_snapshot(&self, selection: Option<u64>) -> Option<crate::desktop::Snapshot> {
        self.settings_snapshot_for(selection, false)
    }

    #[must_use]
    pub fn settings_snapshot_for(
        &self,
        selection: Option<u64>,
        open_app_rules: bool,
    ) -> Option<crate::desktop::Snapshot> {
        use crate::desktop::{AppInfo, Snapshot};
        if self.read_only_daemon
            || self.world.is_lock_frozen()
            || self.is_shutdown_requested()
            || (self.profile == TargetProfile::MacOs && self.inline.is_locked())
            || self.inline.busy()
        {
            return None;
        }
        let state = self.last_tray_state.as_ref();
        let mut apps = BTreeMap::new();
        let mut focus_app = None;
        for (key, win) in self.world.windows() {
            if !win.is_alive() || win.app_id.trim().is_empty() {
                continue;
            }
            let Some(ws) = self.world.window_workspace(key) else {
                continue;
            };
            let name = self.world.workspaces()[ws].name.as_str();
            if selection == Some(win.id.0) && win.id.0 != 0 {
                let state = state?;
                let in_menu = state.mac.by_workspace.get(name).is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|app| app.token == win.id.0 && app.id == win.app_id)
                }) || state
                    .workspaces
                    .iter()
                    .zip(&state.workspace_window_tokens)
                    .any(|(ws, ids)| ws == name && ids.contains(&win.id.0));
                if in_menu {
                    focus_app = Some(win.app_id.clone());
                }
            }
            apps.entry(&win.app_id).or_insert(&win.app_name);
        }
        if selection.is_some() && focus_app.is_none() {
            return None;
        }
        let monitors = self.editor_monitors();
        Some(Snapshot {
            profile: self.profile,
            path: self.config_path.clone(),
            explicit: self.explicit_config_path.is_some(),
            native_tabs: self.config.experimental_native_tabs,
            workspaces: state.map_or_else(
                || {
                    self.world
                        .workspaces()
                        .iter()
                        .map(|(_, ws)| ws.name.as_str().to_owned())
                        .collect()
                },
                |menu| menu.workspaces.clone(),
            ),
            monitors,
            apps: apps
                .into_iter()
                .map(|(id, name)| AppInfo {
                    id: id.clone(),
                    name: name.clone(),
                })
                .collect(),
            focus_app,
            open_app_rules,
        })
    }

    pub fn set_hotkeys_suspended(&mut self, suspended: bool) {
        if self.hotkeys_suspended == suspended {
            return;
        }
        self.hotkeys_suspended = suspended;
        if self.read_only_daemon || self.shutdown_requested {
            return;
        }
        if suspended {
            let tok = self.alloc_cmd_token();
            self.latest_bindings_token = Some(tok);
            self.pending_bg_rpc_tokens.insert(
                tok,
                BgRpcKind::SetBindings {
                    mode: String::new(),
                    fallback_to_main: false,
                },
            );
            self.backend.set_active_bindings_async(
                tok,
                "",
                Arc::new(aero_platform::CompiledKeymap::default()),
            );
        } else if self.enabled {
            if let Some(mode) = self.active_mode.clone() {
                self.reassert_bindings(&mode);
            }
        } else {
            let (disabled_mode, disabled_keymap) = self.disabled_resume_keymap();
            let tok = self.alloc_cmd_token();
            self.latest_bindings_token = Some(tok);
            self.pending_bg_rpc_tokens.insert(
                tok,
                BgRpcKind::SetBindings {
                    mode: disabled_mode.clone(),
                    fallback_to_main: false,
                },
            );
            self.backend
                .set_active_bindings_async(tok, &disabled_mode, disabled_keymap);
        }
    }

    fn handle_tray_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::Quit | TrayAction::ResetAccessibilityTcc => {
                self.handle_shutdown_requested();
            }
            TrayAction::ExitModeToMain => self.urgent_exit_mode_to_main(),
            TrayAction::ToggleEnable => self.handle_tray_toggle_enable(),
            TrayAction::EditAppRule(edit) => self.edit_app_rule(&edit),
            TrayAction::EditConfig | TrayAction::OpenAppRules | TrayAction::AppSettings(_) => {
                let (selection, open_app_rules) = match action {
                    TrayAction::AppSettings(id) => (Some(id), true),
                    TrayAction::OpenAppRules => (None, true),
                    _ => (None, false),
                };
                if let Some(editor) = &self.settings_editor
                    && let Some(snapshot) = self.settings_snapshot_for(selection, open_app_rules)
                {
                    editor.show(snapshot);
                    let pid = editor.pid();
                    if pid > 0 {
                        self.backend
                            .activate_settings_window(pid, self.settings_window_handle);
                    }
                    if self.profile == TargetProfile::MacOs {
                        self.sync_tray_state();
                    }
                }
            }
            TrayAction::ReloadConfig => {
                if self.enabled && !self.read_only_daemon {
                    self.enqueue_internal_cmd(CmdArgs::ReloadConfig {
                        dry_run: false,
                        no_gui: true,
                        warnings_as_errors: false,
                    });
                }
            }
            TrayAction::SwitchWorkspace(name) => {
                if self.enabled
                    && !self.read_only_daemon
                    && let Ok(ws_name) = LogicalWorkspaceName::parse(&name)
                {
                    self.enqueue_internal_cmd(CmdArgs::Workspace {
                        target: aero_cli_args::WorkspaceTarget::Direct(ws_name),
                        auto_back_and_forth: false,
                        fail_if_noop: false,
                        wrap_around: false,
                        explicit_stdin: None,
                    });
                }
            }
            TrayAction::RecoverWindows => {
                if !self.read_only_daemon {
                    // Live non-blocking recovery: unhide Brain-tracked hidden windows & refresh (`C3`).
                    self.emit_enable_off_unhide_plan();
                    self.backend.request_full_refresh(self.topology_epoch);
                    if self.enabled {
                        self.last_dispatched_rects.clear();
                        self.emit_layout_plan();
                    }
                    self.sync_tray_state();
                }
            }
        }
    }

    fn enqueue_internal_cmd(&mut self, cmd: CmdArgs) {
        self.lane2_tx_queue.push_back(QueuedTransaction {
            hotkey_at: None,
            hotkey_epoch: None,
            origin: TransactionOrigin::Internal,
            shell: Shell::Cmd(cmd),
            anchor_window: None,
            anchor_workspace: None,
        });
    }

    fn handle_external_desktop_switch(&mut self, workspace: &str) {
        if !self.enabled
            || self.read_only_daemon
            || self.world.is_lock_frozen()
            || self.lane2_tx_queue.len() >= MAX_EXTERNAL_LANE2_QUEUE
        {
            return;
        }
        if let Ok(ws_name) = LogicalWorkspaceName::parse(workspace) {
            self.enqueue_internal_cmd(CmdArgs::Workspace {
                target: aero_cli_args::WorkspaceTarget::Direct(ws_name),
                auto_back_and_forth: false,
                wrap_around: false,
                fail_if_noop: false,
                explicit_stdin: None,
            });
        }
    }

    fn handle_external_move_window_to_desktop(
        &mut self,
        handle: PlatformWindowHandle,
        workspace: &str,
    ) {
        if !self.enabled
            || self.read_only_daemon
            || self.world.is_lock_frozen()
            || self.lane2_tx_queue.len() >= MAX_EXTERNAL_LANE2_QUEUE
        {
            return;
        }
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        let wid = self.world.windows()[wk].id;
        if let Ok(ws_name) = LogicalWorkspaceName::parse(workspace) {
            self.enqueue_internal_cmd(CmdArgs::MoveNodeToWorkspace {
                target: aero_cli_args::WorkspaceTarget::Direct(ws_name),
                wrap_around: false,
                fail_if_noop: false,
                window_id: Some(wid.0),
                focus_follows_window: false,
                explicit_stdin: None,
            });
        }
    }

    fn handle_external_close_window(&mut self, handle: PlatformWindowHandle) {
        if !self.enabled
            || self.read_only_daemon
            || self.world.is_lock_frozen()
            || self.lane2_tx_queue.len() >= MAX_EXTERNAL_LANE2_QUEUE
        {
            return;
        }
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        let wid = self.world.windows()[wk].id;
        self.enqueue_internal_cmd(CmdArgs::Close {
            quit_if_last_window: false,
            window_id: Some(wid.0),
        });
    }

    fn cancel_x11_activation(&mut self, id: WindowId) {
        self.x11_handoffs.activations.remove(&id);
        self.x11_handoffs.deferred.remove(&id);
    }

    fn handle_external_activate_window(&mut self, handle: PlatformWindowHandle) {
        if !self.enabled
            || self.read_only_daemon
            || self.world.is_lock_frozen()
            || self.shutdown_requested
            || (self.lane2_tx_queue.len() >= MAX_EXTERNAL_LANE2_QUEUE
                && !self.x11_lifetimes.contains_key(&handle))
        {
            return;
        }
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        let wid = self.world.windows()[wk].id;
        let lifetime = self.x11_lifetimes.get(&handle).copied();
        if let Some(epoch) = lifetime {
            if self.x11_handoffs.activations.insert(wid, epoch) == Some(epoch) {
                return;
            }
            if self.lane2_tx_queue.len() >= MAX_EXTERNAL_LANE2_QUEUE {
                self.x11_handoffs.deferred.insert(wid);
                return;
            }
        }
        self.queue_activation(wid, lifetime);
    }

    fn queue_activation(&mut self, wid: WindowId, lifetime: Option<[u32; 4]>) {
        self.lane2_tx_queue.push_back(QueuedTransaction {
            hotkey_at: None,
            hotkey_epoch: None,
            origin: TransactionOrigin::InternalActivate(wid, lifetime),
            shell: Shell::Empty,
            anchor_window: Some(wid),
            anchor_workspace: None,
        });
    }

    fn reassert_bindings(&mut self, mode: &str) {
        if self.hotkeys_suspended {
            return;
        }
        let keymap = self
            .config
            .keymaps
            .iter()
            .find(|km| km.mode == mode)
            .cloned()
            .unwrap_or_else(|| aero_platform::CompiledKeymap {
                mode: mode.to_owned(),
                bindings: Vec::new(),
            });
        let token = self.alloc_cmd_token();
        self.latest_bindings_token = Some(token);
        self.pending_bg_rpc_tokens.insert(
            token,
            BgRpcKind::SetBindings {
                mode: mode.to_owned(),
                fallback_to_main: false,
            },
        );
        self.backend
            .set_active_bindings_async(token, mode, Arc::new(keymap));
    }

    fn urgent_exit_mode_to_main(&mut self) {
        if !self.enabled || self.read_only_daemon || !self.config.modes.contains_key("main") {
            return;
        }
        let already_main = self.active_mode.as_deref() == Some("main");
        // A pending grab may already be active in Shell while Brain still
        // reports main. Reassert main once, without a duplicate mode event.
        let pending_modal = matches!(self.profile, TargetProfile::LinuxGnome | TargetProfile::LinuxKde)
            && self.active_tx.as_ref().and_then(|tx| tx.suspended.as_ref()).is_some_and(|rpc| {
                self.latest_bindings_token == Some(rpc.token)
                    && matches!(&rpc.kind, PendingRpcKind::SetActiveMode { target_mode } if target_mode != "main")
            });
        if already_main && !pending_modal {
            return;
        }
        // Urgent escape hatch: bypasses any suspended Lane-2 RPC (`H8`, `TDD.md §7.3.4`).
        self.reassert_bindings("main");
        if already_main {
            return;
        }
        self.active_mode = Some("main".to_owned());
        self.hub.publish(&ServerEvent::ModeChanged {
            mode: Some("main".to_owned()),
        });
        if !matches!(self.config.on_mode_changed, Shell::Empty) {
            self.lane2_tx_queue.push_back(QueuedTransaction {
                hotkey_at: None,
                hotkey_epoch: None,
                origin: TransactionOrigin::Internal,
                shell: self.config.on_mode_changed.clone(),
                anchor_window: None,
                anchor_workspace: None,
            });
        }
        self.sync_tray_state();
        self.sync_ewmh_desktops();
    }

    fn handle_tray_toggle_enable(&mut self) {
        if self.read_only_daemon {
            return;
        }
        if self.enabled {
            // Turning Off is urgent: cancel any hung suspended tx & disable immediately (`H8`).
            if self.profile != TargetProfile::LinuxGnome {
                self.cancel_active_transaction("disabled via tray");
            }
            self.abort_active_user_drag();
            self.set_enabled(false);
            self.active_mode = None;
            if !self.hotkeys_suspended {
                let (disabled_mode, disabled_keymap) = self.disabled_resume_keymap();
                let tok = self.alloc_cmd_token();
                self.latest_bindings_token = Some(tok);
                self.pending_bg_rpc_tokens.insert(
                    tok,
                    BgRpcKind::SetBindings {
                        mode: disabled_mode.clone(),
                        fallback_to_main: false,
                    },
                );
                self.backend
                    .set_active_bindings_async(tok, &disabled_mode, disabled_keymap);
            }
            // Supersede the tentative grab before cancellation so restoring it
            // cannot consume the last available ungrab slot.
            if self.profile == TargetProfile::LinuxGnome {
                self.cancel_active_transaction("disabled via tray");
            }
            self.hub.publish(&ServerEvent::ModeChanged { mode: None });
            self.sync_runtime_backend_config();
            self.emit_enable_off_unhide_plan();
            self.sync_tray_state();
        } else {
            self.enqueue_internal_cmd(CmdArgs::Enable {
                target_state: aero_cli_args::ToggleArg::On,
                fail_if_noop: false,
            });
        }
    }

    fn confirm_focus(&mut self, focus_gen: u64, target: Option<PlatformWindowHandle>) {
        // Gate the observation too: a late receipt must not mask a
        // failed transfer or erase a newer native focus change.
        if self.focus_fsm.expectation().is_some_and(|exp| {
            exp.focus_gen == focus_gen
                && exp.target == target
                && exp.settled_until.is_none()
                && self.now < exp.hard_deadline
        }) {
            self.last_observed_native_focus = target;
            self.focus_fsm.on_focus_applied(focus_gen, self.now);
        }
    }

    fn retry_failed_hides(&mut self) {
        let released = self.retry_x11_retirements();

        // A storage fault must not need a second user command to converge.
        if !self.world.is_lock_frozen()
            && (released
                || self
                    .kwin_wal_retries
                    .values()
                    .chain(self.x11_wal_retries.values())
                    .filter_map(|r| r.deadline())
                    .any(|at| self.now >= at))
        {
            self.emit_layout_plan_inner(true);
            for retry in self.kwin_wal_retries.values_mut() {
                if retry.deadline().is_some_and(|at| self.now >= at) {
                    *retry = StorageRetry::Exhausted;
                }
            }
            // A no-longer-eligible window must not keep the idle sweep armed.
            self.x11_wal_retries
                .retain(|_, r| r.deadline().is_none_or(|at| at > self.now));
        }
    }

    fn record_kwin_hide_failure(&mut self, handle: PlatformWindowHandle, kind: WalFailure) {
        if self.enabled && self.coordinator.kwin_receipts() {
            if self.coordinator.kwin_identity(handle).is_some() {
                self.pending_native_shows.insert(handle, (0, 0));
            }
            let retry = StorageRetry::failed(self.kwin_wal_retries.get(&handle), self.now, kind);
            self.kwin_wal_retries.insert(handle, retry);
        }
    }

    fn record_x11_hide_failure(&mut self, handle: PlatformWindowHandle, kind: WalFailure) {
        if self.pending_x11_hides.contains_key(&handle) && self.enabled {
            let retry = StorageRetry::failed(self.x11_wal_retries.get(&handle), self.now, kind);
            self.x11_wal_retries.insert(handle, retry);
        }
    }

    fn handle_access_denied(&mut self, handle: PlatformWindowHandle) {
        // Mark `Unmanageable(AccessDenied)` & remove from tiling tree (no blank gap, `TDD.md §6.4`).
        self.unmanageable_handles
            .insert(handle, UnmanageableReason::AccessDenied);
        self.hidden_handles.remove(&handle);
        self.last_dispatched_rects.remove(&handle);
        self.last_dispatched_floating.remove(&handle);
        self.geometry_fsm.remove_handle(handle);
        self.forget_non_corner(handle);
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

    fn reduce_apply_outcome(&mut self, outcome: ApplyOutcome, at: SimInstant) {
        self.handle_show_readback(&outcome);
        match outcome {
            ApplyOutcome::WindowGone { handle, tx_gen }
                if self.async_kde() && self.kwin_generation.get(&handle) != Some(&tx_gen) => {}
            ApplyOutcome::WindowGone { handle, tx_gen }
            | ApplyOutcome::AccessDenied { handle, tx_gen }
                if self.profile == TargetProfile::MacOs
                    && self.mac_geometry_generation.get(&handle)
                        != Some(&(tx_gen, self.topology_epoch)) => {}
            ApplyOutcome::FocusApplied { focus_gen, target } => {
                self.confirm_focus(focus_gen, target);
            }
            ApplyOutcome::WindowGone { handle, .. } => {
                // Ignore stale `WindowGone` if the window was already remapped to a new handle (`TDD.md §6.4`).
                if self.world.window_by_handle(handle).is_none() {
                    return;
                }
                self.handle_window_destroyed(handle);
            }
            ApplyOutcome::AccessDenied { handle, .. } => self.handle_access_denied(handle),
            ApplyOutcome::GnomeHideRejected { plan_id, epoch, .. } => {
                self.rejected_gnome_hides(plan_id, epoch);
            }
            ApplyOutcome::WalFailed {
                kind,
                plan_id,
                wal_seq,
                reason,
            } => {
                // Only this Stage B was aborted. Earlier hides may still need restoration.
                self.wal_warning_active = Some(format!(
                    "WAL commit failed (plan={plan_id}, wal_seq={wal_seq}): {reason}"
                ));
                let mut release = false;
                if self.profile == TargetProfile::LinuxX11 {
                    self.last_x11_wal_failure = Some((plan_id, wal_seq, kind));
                }
                if let Some(aborted_hides) = self.plan_hidden_handles.remove(&plan_id) {
                    for h in aborted_hides {
                        // Only roll back handles not already superseded by a newer plan!
                        if self.handle_last_plan_id.get(&h).copied() == Some(plan_id) {
                            self.record_x11_hide_failure(h, kind);
                            self.record_kwin_hide_failure(h, kind);
                            if self
                                .pending_x11_hides
                                .get(&h)
                                .is_some_and(|&(_, retry)| retry)
                            {
                                // An earlier Stage B may already have reached the worker.
                                continue;
                            }
                            if self.keep_prior_hide(h, Some(kind)) {
                                continue;
                            }
                            release |= self.mac_parks.remove(&h).is_some_and(|p| p.held);
                            self.pending_x11_hides.remove(&h);
                            self.hidden_handles.remove(&h);
                            self.geometry_fsm.remove_handle(h);
                        }
                    }
                }
                if release {
                    self.emit_layout_plan();
                }
                self.sync_tray_state();
            }
            ApplyOutcome::HandleRemapped {
                old_handle,
                new_handle,
            } => {
                self.handle_window_remapped(old_handle, new_handle);
                if self.queued_mac_shows.contains_key(&new_handle) {
                    // The replacement already owns the new generation.
                    return;
                }
                // Transition interrupted `Applying` geometry FSM cleanly to `Idle` (`TDD.md §6.3 B`, `H5`)
                // and invalidate `last_dispatched_rects` so the next layout pass re-applies `new_handle`.
                let tol = self.tolerance_for_handle(Some(new_handle));
                let _ = self.geometry_fsm.on_apply_outcome(
                    &ApplyOutcome::HandleRemapped {
                        old_handle,
                        new_handle,
                    },
                    tol,
                    self.now,
                );
                let _ = self.last_dispatched_rects.remove(&new_handle);
            }
            ApplyOutcome::ParkUnconfirmed { handle, tx_gen } => {
                self.park_unconfirmed(handle, tx_gen);
            }
            ref other => self.reduce_geometry_outcome(other, at),
        }
    }

    fn forget_gnome_intent(&mut self, handle: PlatformWindowHandle) {
        if self.async_gnome() {
            self.unobserved_moves.remove(&handle);
            self.gnome_retries.obligations.remove(&handle);
            self.interrupt_gnome_hides(Some(handle));
            self.handle_last_plan_id.remove(&handle);
            self.gnome_retries.restore.remove(&handle);
            self.gnome_retries.deadlines.remove(&handle);
        }
    }

    fn rejected_gnome_hides(&mut self, plan_id: u64, epoch: u64) {
        if !self.enabled || self.gnome_retry_frozen() || self.gnome_retries.epoch != Some(epoch) {
            return;
        }
        let Some(handles) = self.plan_hidden_handles.remove(&plan_id) else {
            return;
        };
        for handle in handles {
            if self.handle_last_plan_id.get(&handle) == Some(&plan_id)
                && matches!(
                    self.gnome_retries.pending.get(&handle),
                    Some(PendingGnomeHide::InFlight(_))
                )
                && !self.keep_prior_hide(handle, None)
            {
                self.hidden_handles.remove(&handle);
                self.geometry_fsm.remove_handle(handle);
            }
        }
    }

    /// A failed hide does not discharge previous ownership.
    fn keep_prior_hide(
        &mut self,
        handle: PlatformWindowHandle,
        failure: Option<WalFailure>,
    ) -> bool {
        if self.async_gnome() {
            self.gnome_retries.pending.remove(&handle);
            if self.enabled {
                let retries = &mut self.gnome_retries.deadlines;
                let next = match failure {
                    Some(kind) => StorageRetry::failed(retries.get(&handle), self.now, kind),
                    // A rejected Stage B shares the first retry budget, but
                    // cannot prove a missed WAL acknowledgement.
                    None if retries.contains_key(&handle) => StorageRetry::Exhausted,
                    None => StorageRetry::Scheduled(self.now.plus_millis(100)),
                };
                retries.insert(handle, next);
            }
            return self.tracks_gnome_hide(handle);
        }
        self.mac_parks.contains_key(&handle)
            && self.world.window_by_handle(handle).is_some_and(|wk| {
                let win = &self.world.windows()[wk];
                self.coordinator
                    .owns_park(handle, win.pid, win.process_start_time)
            })
    }

    // A refused move may have left a visible window. Stop carrying this
    // attempt without releasing ownership or retrying it.
    fn park_unconfirmed(&mut self, handle: PlatformWindowHandle, tx_gen: u64) {
        if let Some(park) = self.mac_parks.get_mut(&handle)
            && park.awaits_result(tx_gen, self.topology_epoch)
            && park.op.method == HideMethod::CornerPark
            && park.op.resize_park.is_none()
        {
            park.state = MacHideState::Settled;
        }
    }

    fn reduce_geometry_outcome(&mut self, other: &ApplyOutcome, at: SimInstant) {
        if let ApplyOutcome::Hidden { handle, tx_gen } = *other {
            self.renew_gnome_restore(handle, tx_gen);
        }
        if let ApplyOutcome::Hidden { handle, tx_gen }
        | ApplyOutcome::ParkSizeChanged { handle, tx_gen, .. } = other
        {
            if self.kwin_generation.get(handle) == Some(tx_gen)
                && matches!(other, ApplyOutcome::Hidden { .. })
            {
                self.kwin_wal_retries.remove(handle);
            }
            if self.async_gnome()
                && matches!(other, ApplyOutcome::Hidden { .. })
                && self.gnome_retries.pending.get(handle)
                    == Some(&PendingGnomeHide::InFlight(*tx_gen))
            {
                self.gnome_retries.pending.remove(handle);
                self.gnome_retries.deadlines.remove(handle);
            }
            if let Some(park) = self.mac_parks.get_mut(handle) {
                if !park.awaits_result(*tx_gen, self.topology_epoch) {
                    return;
                }
                park.state = MacHideState::Settled;
                if park.op.method == HideMethod::MacMinimizePending
                    && matches!(other, ApplyOutcome::Hidden { .. })
                {
                    // The first affirmative AX read can precede AppKit's final display
                    // constraints. Commit ownership now, but coalesce sibling moves
                    // through the end of the animation, bounded by the original deadline.
                    park.transfer_deadline = park
                        .transfer_deadline
                        .min(self.now.saturating_add_us(200_000));
                    self.confirm_native_show(
                        *handle,
                        *tx_gen,
                        crate::coordinator::ShowEvidence::Minimized,
                    );
                    return;
                }
                if let ApplyOutcome::ParkSizeChanged {
                    observed_rect: r, ..
                } = other
                {
                    let restore = park.op.restore_rect;
                    if !park.shrank
                        && park.op.park_position == Some(Point::new(r.x, r.y))
                        && r.width > 0
                        && r.height > 0
                        && r.width <= restore.width
                        && r.height <= restore.height
                        && (r.width < restore.width || r.height < restore.height)
                    {
                        park.shrank = true;
                        self.emit_layout_plan();
                        return;
                    }
                }
            }
            if self
                .pending_x11_hides
                .get(handle)
                .is_some_and(|(generation, _)| generation == tx_gen)
            {
                self.pending_x11_hides.remove(handle);
                self.x11_wal_retries.remove(handle);
            }
        }
        let tol = self.tolerance_for_handle(outcome_handle(other));
        if self.profile == TargetProfile::MacOs
            && self.world.monitors().len() > 1
            && self.geometry_fsm.defer_macos_resize(other, tol, at)
        {
            return;
        }
        match self.geometry_fsm.on_apply_outcome(other, tol, self.now) {
            GeometryOutcomeAction::EnteredClamped { min_size } => {
                if let Some(h) = outcome_handle(other)
                    && let Some(wk) = self.world.window_by_handle(h)
                {
                    self.world
                        .set_window_manageability(wk, Manageability::Clamped { min_size });
                }
            }
            GeometryOutcomeAction::ClearedClamped => {
                if let Some(h) = outcome_handle(other)
                    && let Some(wk) = self.world.window_by_handle(h)
                {
                    self.world
                        .set_window_manageability(wk, Manageability::Managed);
                }
            }
            GeometryOutcomeAction::NeedsRetry => {
                if let Some(h) = outcome_handle(other) {
                    let _ = self.last_dispatched_rects.remove(&h);
                    self.emit_layout_plan_inner(false);
                }
            }
            GeometryOutcomeAction::None => {}
        }
    }

    fn async_kde(&self) -> bool {
        self.profile == TargetProfile::LinuxKde && !self.sync_plan_execution
    }

    // A Lane 1 mismatch may dispatch a retry before this sample drains.
    // Fence only the superseded handle, not unrelated plan generations.
    fn superseded_geometry(&self, handle: PlatformWindowHandle, queued_gen: u64) -> bool {
        if self.async_gnome() {
            return matches!(
                self.geometry_fsm.state(handle),
                Some(crate::echo::GeometryState::Applying { expected_gen, .. })
                    if *expected_gen > queued_gen
            );
        }
        self.async_kde()
            && self
                .kwin_generation
                .get(&handle)
                .is_some_and(|latest| *latest > queued_gen)
    }

    fn confirm_kwin_geometry(
        &mut self,
        handle: PlatformWindowHandle,
        generation: u64,
        rect: Rect,
        tolerance: i32,
    ) {
        if self.async_kde() && self.kwin_generation.get(&handle) == Some(&generation) {
            self.geometry_fsm
                .confirm_matching_configure(handle, generation, rect, tolerance, self.now);
        }
    }

    fn drain_background_geometry(&mut self) -> bool {
        let mut did_work = false;
        let geom_items: Vec<_> = std::mem::take(&mut self.bg_geometry).into_iter().collect();
        for (handle, sample) in geom_items {
            let GeometrySample {
                rect,
                down: left_mouse_down,
                at,
                generation: queued_gen,
                before_mac_show,
            } = sample;
            did_work = true;
            self.advance_now(at);
            if self.superseded_geometry(handle, queued_gen) {
                continue;
            }
            // A compositor can report button-up geometry before its authoritative
            // grab-end (including cancellation). Only that end can commit the move.
            if self
                .active_user_drag
                .as_ref()
                .is_some_and(|drag| drag.handle == handle && drag.native_start.is_some())
                || (left_mouse_down && self.last_native_drag_end.is_some_and(|end| at <= end))
                || self
                    .last_left_mouse_down_at
                    .is_some_and(|press| at < press && left_mouse_down)
            {
                continue;
            }
            if !left_mouse_down && self.observe_mac_move(handle, rect, at) {
                continue;
            }
            if !left_mouse_down {
                // Recover from a dropped OS `LeftMouseUp` (`H1`).
                self.left_mouse_down = false;
            }
            // Mask stale `left_mouse_down: true` AX samples delivered after `LeftMouseUp` (`H1`)!
            let effective_down = if left_mouse_down
                && !self.left_mouse_down
                && self.last_left_mouse_up_at.is_some_and(|up| {
                    at <= up || self.last_left_mouse_down_at.is_none_or(|down| up >= down)
                }) {
                false
            } else {
                left_mouse_down
            };
            let is_focused = self
                .world
                .global_focus()
                .window
                .and_then(|wk| self.world.windows()[wk].platform_handle())
                == Some(handle);
            if self.ignore_queued_mac_geometry(
                handle,
                before_mac_show,
                effective_down && is_focused,
            ) {
                continue;
            }
            let tol = self.tolerance_for_handle(Some(handle));
            let baseline = self.geometry_fsm.clamped_observed_rect(handle);
            self.confirm_kwin_geometry(handle, queued_gen, rect, tol);
            match self.geometry_fsm.on_geometry_observed(
                handle,
                rect,
                effective_down,
                is_focused,
                tol,
                at,
            ) {
                GeometryObservationAction::Absorb => {
                    if let Some(drag) = self.active_user_drag.as_mut()
                        && drag.handle == handle
                    {
                        drag.last_observed_rect = rect;
                    }
                }
                GeometryObservationAction::EnterUserDrag => {
                    self.begin_user_drag_tracking(handle, Some(rect), baseline);
                }
                GeometryObservationAction::CommitUserDrag { final_rect } => {
                    self.commit_user_drag(handle, final_rect, None, false);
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

        did_work
    }

    fn drain_background(&mut self) -> bool {
        let mut did_work = self.drain_background_geometry();
        if let Some((point, hit, at)) = self.bg_pointer_moved.take() {
            did_work = true;
            self.advance_now(at);
            self.handle_pointer_moved(point, hit, at);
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
            self.update_prev_live_focus();
            self.emit_layout_plan();
            self.sync_ewmh_desktops();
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

    fn window_detected_overridden_by_launch(
        &self,
        cb: &aero_config::WindowDetectedCallback,
        wk: WindowKey,
        title_hydration_only: bool,
    ) -> bool {
        let win = &self.world.windows()[wk];
        // Late titles hydrate ordinary callbacks, not initial placement preferences.
        let exact = !title_hydration_only
            && self
                .config
                .window_launch
                .get(&win.app_id)
                .is_some_and(|titles| titles.contains_key(&win.title));
        (exact && cb.simple_window_launch_matches(&win.app_id, &win.title))
            || ((exact || self.config.app_launch.contains_key(&win.app_id))
                && cb
                    .simple_app_launch_rule()
                    .is_some_and(|(id, _)| id == win.app_id))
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
        let mut newly_fired: Vec<usize> = Vec::new();

        for (idx, cb) in self.config.on_window_detected.iter().enumerate() {
            if self
                .fired_window_callbacks
                .get(&wid)
                .is_some_and(|s| s.contains(&idx))
            {
                continue;
            }
            if title_hydration_only && !callback_references_window_title(cb) {
                continue;
            }
            if callback_matches_window(&ctx, cb, wk) {
                newly_fired.push(idx);
                if !self.window_detected_overridden_by_launch(cb, wk, title_hydration_only) {
                    to_run.push(cb.run.clone());
                }
                if !cb.check_further_callbacks {
                    break;
                }
            }
        }
        if !newly_fired.is_empty() {
            self.fired_window_callbacks
                .entry(wid)
                .or_default()
                .extend(newly_fired);
        }
        for shell in to_run {
            self.lane2_tx_queue.push_back(QueuedTransaction {
                hotkey_at: None,
                hotkey_epoch: None,
                origin: TransactionOrigin::WindowDetected { window_id: wid },
                shell,
                anchor_window: Some(wid),
                anchor_workspace: None,
            });
        }
    }

    pub(super) fn abort_active_user_drag(&mut self) {
        self.mac_move = None;
        self.option_press = None;
        self.left_mouse_down = false;
        if let Some(drag) = self.active_user_drag.take() {
            if let Some(wk) = self.world.window_by_handle(drag.handle) {
                self.world.set_window_user_manipulating(wk, false);
            }
            let _ = self
                .geometry_fsm
                .finish_user_manipulating(drag.handle, drag.last_observed_rect);
        }
    }

    fn abort_user_drag_for_handle(&mut self, handle: PlatformWindowHandle) {
        if self
            .active_user_drag
            .as_ref()
            .is_some_and(|d| d.handle == handle)
        {
            self.abort_active_user_drag();
        }
    }

    fn can_drag(&self, wk: WindowKey) -> bool {
        let win = &self.world.windows()[wk];
        self.enabled
            && !self.read_only_daemon
            && !self.world.is_lock_frozen()
            && !win.is_fullscreen
            && win.is_focusable_inhabited()
            && matches!(
                win.placement(),
                WindowPlacement::Tiling { .. } | WindowPlacement::Floating { .. }
            )
            && self
                .world
                .window_workspace(wk)
                .is_some_and(|ws| self.world.is_workspace_visible(ws))
    }

    fn start_native_drag(
        &mut self,
        handle: PlatformWindowHandle,
        alt_start: Option<Rect>,
        at: SimInstant,
    ) {
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        if self.last_native_drag_end.is_some_and(|end| at < end)
            || !self.can_drag(wk)
            || matches!(
                self.geometry_fsm.state(handle),
                Some(crate::echo::GeometryState::Hidden { .. })
            )
            || self
                .active_user_drag
                .as_ref()
                .is_some_and(|d| d.native_start.is_some_and(|start| start >= at))
        {
            return;
        }
        self.abort_active_user_drag();
        self.begin_user_drag_tracking(
            handle,
            None,
            self.geometry_fsm.clamped_observed_rect(handle),
        );
        if let Some(drag) = &mut self.active_user_drag {
            drag.native_start = Some(at);
            if let Some(rect) = alt_start {
                drag.start_rect = rect;
                drag.alt_move = true;
            }
            self.geometry_fsm.on_user_drag_started(handle);
        }
    }

    fn begin_user_drag_tracking(
        &mut self,
        handle: PlatformWindowHandle,
        observed_rect: Option<Rect>,
        clamped_rect: Option<Rect>,
    ) {
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        if !self.can_drag(wk) {
            let _ = self
                .geometry_fsm
                .finish_user_manipulating(handle, observed_rect.unwrap_or_default());
            return;
        }
        self.mac_move = None;
        self.world.set_window_user_manipulating(wk, true);
        self.take_mac_show(handle);
        self.gnome_retries.pointer_generation += 1;
        if self.profile == TargetProfile::LinuxX11 {
            self.pending_native_shows.remove(&handle);
        }
        if self
            .active_user_drag
            .as_ref()
            .is_some_and(|d| d.handle == handle)
        {
            if let (Some(drag), Some(rect)) = (self.active_user_drag.as_mut(), observed_rect) {
                drag.last_observed_rect = rect;
            }
            return;
        }
        let win = &self.world.windows()[wk];
        let start_rect = match win.placement() {
            WindowPlacement::Tiling { .. } => clamped_rect
                .or(win.last_physical_rect)
                .or(win.last_virtual_rect)
                .unwrap_or(win.last_restore_rect),
            WindowPlacement::Floating { .. } => win.floating_rect.unwrap_or(win.last_restore_rect),
            _ => return,
        };
        let skip_resize =
            win.is_fullscreen || !matches!(win.placement(), WindowPlacement::Tiling { .. });
        let (h_snaps, v_snaps) = if skip_resize {
            (Vec::new(), Vec::new())
        } else {
            (
                self.world.snapshot_drag_resize(wk, Orientation::Horizontal),
                self.world.snapshot_drag_resize(wk, Orientation::Vertical),
            )
        };
        self.active_user_drag = Some(ActiveUserDrag {
            handle,
            native_start: None,
            alt_move: self
                .option_press
                .take()
                .is_some_and(|p| start_rect.contains_point(p)),
            start_rect,
            last_observed_rect: observed_rect.unwrap_or(start_rect),
            h_snaps,
            v_snaps,
            skip_resize,
        });
    }

    fn commit_user_drag(
        &mut self,
        handle: PlatformWindowHandle,
        final_rect: Rect,
        drop_point: Option<Point>,
        move_only: bool,
    ) {
        let drag = self.active_user_drag.take_if(|d| d.handle == handle);
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        self.world.set_window_user_manipulating(wk, false);
        // Never mutate tiling/floating layout when disabled or running in `--read-only` (`v0.4.0 H1`).
        if !self.can_drag(wk) {
            return;
        }
        match self.world.windows()[wk].placement() {
            WindowPlacement::Floating { workspace: cur_ws } => {
                // Reparent floating window by `final_rect.center()` without double-scaling (`H2`).
                let target_ws = monitor_at_point(&self.world, final_rect.center())
                    .map_or(cur_ws, |mk| self.world.monitors()[mk].visible_workspace());
                let _ = self
                    .world
                    .reparent_floating_window_from_user_drag(wk, target_ws, final_rect);
                self.last_dispatched_rects.insert(handle, final_rect);
                self.publish_state_diff_events();
            }
            WindowPlacement::Tiling { .. } => {
                if let Some(drag) = drag {
                    self.apply_tiling_user_drag(wk, &drag, final_rect, drop_point, move_only);
                }
                let _ = self.last_dispatched_rects.remove(&handle);
                self.emit_layout_plan();
                self.publish_state_diff_events();
            }
            _ => {}
        }
    }

    fn apply_tiling_user_drag(
        &mut self,
        wk: WindowKey,
        drag: &ActiveUserDrag,
        final_rect: Rect,
        drop_point: Option<Point>,
        move_only: bool,
    ) {
        let unit_scale = self
            .world
            .window_workspace(wk)
            .and_then(|ws| {
                self.world
                    .monitors()
                    .get(self.world.workspaces()[ws].monitor())
            })
            .map_or(1.0, |m| m.info.unit_scale());
        #[allow(clippy::cast_possible_truncation)]
        let thresh = (5.0 * unit_scale).round().max(1.0) as i32;

        let dw = final_rect.width.saturating_sub(drag.start_rect.width);
        let dh = final_rect.height.saturating_sub(drag.start_rect.height);
        let resized = dw.abs() > thresh || dh.abs() > thresh;

        if resized && !move_only && !drag.skip_resize {
            // Independent 4-edge multi-level drag-resize (`C2`, `H1`, `resizeWithMouse.swift:67`).
            let left_delta = drag.start_rect.x.saturating_sub(final_rect.x);
            let right_delta = final_rect.right().saturating_sub(drag.start_rect.right());
            let top_delta = drag.start_rect.y.saturating_sub(final_rect.y);
            let bottom_delta = final_rect.bottom().saturating_sub(drag.start_rect.bottom());

            // Fallback to `After` when `Before` is a no-op (e.g. leftmost/topmost boundary tile
            // with Option+drag or app origin snapping, `M3`).
            let h_applied = left_delta.abs() > thresh
                && self.world.apply_multi_level_drag_resize(
                    &drag.h_snaps,
                    DragSide::Before,
                    f64::from(left_delta),
                );
            if !h_applied && right_delta.abs() > thresh {
                let _ = self.world.apply_multi_level_drag_resize(
                    &drag.h_snaps,
                    DragSide::After,
                    f64::from(right_delta),
                );
            }
            let v_applied = top_delta.abs() > thresh
                && self.world.apply_multi_level_drag_resize(
                    &drag.v_snaps,
                    DragSide::Before,
                    f64::from(top_delta),
                );
            if !v_applied && bottom_delta.abs() > thresh {
                let _ = self.world.apply_multi_level_drag_resize(
                    &drag.v_snaps,
                    DragSide::After,
                    f64::from(bottom_delta),
                );
            }
            return;
        }

        // Move / drag-to-swap (same workspace) or cross-monitor drag-to-move (`C3`).
        let dx = final_rect.x.saturating_sub(drag.start_rect.x).abs();
        let dy = final_rect.y.saturating_sub(drag.start_rect.y).abs();
        if dx >= thresh || dy >= thresh {
            if drag.alt_move && !drag.skip_resize {
                if let Some(workspace) = self.world.window_workspace(wk) {
                    let target = monitor_at_point(&self.world, final_rect.center())
                        .map_or(workspace, |mk| {
                            self.world.monitors()[mk].visible_workspace()
                        });
                    self.world.reset_closed_windows_cache();
                    if self.world.set_window_placement(
                        wk,
                        WindowPlacement::Floating { workspace },
                        None,
                        MruPolicy::PromoteToFront,
                    ) {
                        self.world
                            .reparent_floating_window_from_user_drag(wk, target, final_rect);
                    }
                }
                return;
            }
            let pt = drop_point.unwrap_or_else(|| final_rect.center());
            if let Some(mk) = monitor_at_point(&self.world, pt) {
                let target_ws = self.world.monitors()[mk].visible_workspace();
                let _ = self.world.commit_tiling_mouse_drop(wk, target_ws, pt);
            }
        }
    }

    // --- Lane-2 Serialized ShellTransaction Engine (`TDD.md §6.2.1–§6.2.2`) ---

    fn drive_lane2(&mut self) {
        loop {
            if self.active_tx.is_none() {
                if self.lane2_tx_queue.len() < MAX_EXTERNAL_LANE2_QUEUE
                    && let Some(id) = self.x11_handoffs.deferred.pop_first()
                    && let Some(&epoch) = self.x11_handoffs.activations.get(&id)
                {
                    self.queue_activation(id, Some(epoch));
                }
                let Some(next) = self.lane2_tx_queue.pop_front() else {
                    break;
                };
                if let TransactionOrigin::InternalActivate(id, Some(epoch)) = next.origin {
                    if self.x11_handoffs.activations.get(&id) != Some(&epoch) {
                        continue;
                    }
                    self.x11_handoffs.activations.remove(&id);
                }
                if let Some(probe) = &mut self.loaded {
                    probe.activate(&next);
                }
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
        if let Some(probe) = &mut self.loaded {
            probe.enter();
        }

        while let Some(frame) = tx.frames.pop() {
            match self.step_shell_frame(&mut tx, frame) {
                FrameStepControl::Continue => {}
                FrameStepControl::Abort => break,
                FrameStepControl::Suspended => {
                    if let Some(probe) = &mut self.loaded {
                        probe.finish(None);
                    }
                    self.active_tx = Some(tx);
                    return false;
                }
            }
        }

        // Transaction finished: flush final layout plan, publish diff events, and reply!
        self.emit_layout_plan_inner(false);
        self.publish_state_diff_events();
        if let Some(probe) = &mut self.loaded {
            probe.finish(Some(tx.last_exit_code));
        }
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
            ShellFrame::SetAnchorWindow(wid) => {
                tx.anchor_window = wid;
                FrameStepControl::Continue
            }
            ShellFrame::RestorePipeInput { prev_pipe_input } => {
                tx.pipe_input = prev_pipe_input;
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
                if tx.last_exit_code == 0
                    && let Some(next_shell) = remaining.pop_front()
                {
                    if !remaining.is_empty() {
                        tx.frames.push(ShellFrame::AndRest { remaining, depth });
                    }
                    tx.frames.push(ShellFrame::ExecShell {
                        shell: next_shell,
                        depth,
                    });
                }
                FrameStepControl::Continue
            }
            ShellFrame::OrRest {
                mut remaining,
                depth,
            } => {
                if tx.last_exit_code != 0
                    && let Some(next_shell) = remaining.pop_front()
                {
                    if !remaining.is_empty() {
                        tx.frames.push(ShellFrame::OrRest { remaining, depth });
                    }
                    tx.frames.push(ShellFrame::ExecShell {
                        shell: next_shell,
                        depth,
                    });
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
            ShellFrame::ActivateWindow { window_id } => {
                self.exec_internal_activate_window(tx, window_id)
            }
        }
    }

    fn exec_internal_activate_window(
        &mut self,
        tx: &mut ActiveTransaction,
        window_id: WindowId,
    ) -> FrameStepControl {
        if !self.enabled
            || self.read_only_daemon
            || self.world.is_lock_frozen()
            || self.shutdown_requested
        {
            return FrameStepControl::Continue;
        }
        let Some(wk) = self.world.window_by_id(window_id) else {
            return FrameStepControl::Continue;
        };
        if self.world.windows()[wk].is_pending_close() {
            return FrameStepControl::Continue;
        }
        let prev_focus = self.world.global_focus().window;
        let prev_mon = self.world.workspaces()[self.world.global_focus().workspace].monitor();
        let live_handle = self.world.windows()[wk].platform_handle();

        match self.world.windows()[wk].placement() {
            WindowPlacement::NativeMinimized { .. } => {
                let target_ws = self.world.global_focus().workspace;
                let placement = restored_placement_for(&self.world, wk, target_ws);
                if let Some(h) = live_handle {
                    // The client is still unmapped. Arm the ordinary pending
                    // show path so even a focus-only successor carries Stage A.
                    if self.x11_lifetimes.contains_key(&h) {
                        self.hidden_handles.insert(h);
                    }
                    self.last_dispatched_rects.remove(&h);
                    self.last_dispatched_floating.remove(&h);
                    self.geometry_fsm.remove_handle(h);
                }
                let _ =
                    self.world
                        .set_window_placement(wk, placement, None, MruPolicy::PromoteToFront);
            }
            WindowPlacement::NativeHiddenApp { workspace, .. } => {
                let placement = restored_placement_for(&self.world, wk, workspace);
                if let Some(h) = live_handle {
                    self.last_dispatched_rects.remove(&h);
                    self.last_dispatched_floating.remove(&h);
                    self.geometry_fsm.remove_handle(h);
                }
                let _ =
                    self.world
                        .set_window_placement(wk, placement, None, MruPolicy::PromoteToFront);
            }
            _ => {}
        }

        let _ = self.world.focus_window(wk, false);
        // Never pre-set `last_dispatched_focus`/`last_observed_native_focus`; force Stage B
        // `FocusOp { raise: true }` strictly AFTER Stage A maps/unhides (`C3`).
        if live_handle.is_some() && self.last_dispatched_focus == live_handle {
            self.last_dispatched_focus = None;
        }
        self.world.refresh_model();
        self.update_prev_live_focus();
        self.enqueue_focus_change_hooks(prev_focus, prev_mon, tx);
        FrameStepControl::Continue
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
                preserve_stdin,
                increment_depth,
            } => {
                let next_depth = if increment_depth { depth + 1 } else { depth };
                if !preserve_stdin {
                    let prev_pipe_input = std::mem::take(&mut tx.pipe_input);
                    tx.frames
                        .push(ShellFrame::RestorePipeInput { prev_pipe_input });
                }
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
            CmdStepOutcome::PushAnchoredShells {
                items,
                increment_depth,
            } => {
                let next_depth = if increment_depth { depth + 1 } else { depth };
                if !items.is_empty() {
                    tx.frames.push(ShellFrame::RestoreAnchor {
                        prev_window: tx.anchor_window,
                        prev_workspace: tx.anchor_workspace.clone(),
                    });
                    for (wid, sub_shell) in items.into_iter().rev() {
                        tx.frames.push(ShellFrame::ExecShell {
                            shell: sub_shell,
                            depth: next_depth,
                        });
                        tx.frames.push(ShellFrame::SetAnchorWindow(Some(wid)));
                    }
                }
                FrameStepControl::Continue
            }
            CmdStepOutcome::Suspend {
                token,
                mut kind,
                pid_hint,
            } => {
                // Flush accumulated layout diff BEFORE suspending (`TDD.md §6.2.2`).
                self.emit_layout_plan_inner(false);
                self.publish_state_diff_events();
                self.queue_pointer_query(&mut kind, token);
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

    fn queue_pointer_query(&mut self, kind: &mut PendingRpcKind, token: CommandToken) {
        // A focus hook's own layout flush is not a superseding command.
        if let PendingRpcKind::QueryPointerForMoveMouse {
            gnome_origin: Some(origin),
            ..
        } = kind
        {
            let flushed = origin.plan_id != self.plan_id;
            origin.plan_id = self.plan_id;
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::QueryGnomePointer {
                    epoch: origin.epoch,
                    plan_id: origin.plan_id,
                    flushed,
                    token,
                });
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
        self.update_prev_live_focus();
        self.enqueue_focus_change_hooks(prev_focus, prev_mon, tx);
    }

    fn enqueue_focus_change_hooks(
        &self,
        prev_focus: Option<WindowKey>,
        prev_mon: aero_core::MonitorKey,
        tx: &mut ActiveTransaction,
    ) {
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

    fn finish_native_registration(
        &mut self,
        token: CommandToken,
        target_mode: &str,
        result: Result<RpcPayload, PlatformError>,
    ) -> Result<RpcPayload, PlatformError> {
        if self.latest_bindings_token != Some(token) {
            // A tray escape may already have installed a newer keymap.
            return Err(PlatformError::OsError("Mode command superseded".into()));
        }
        if self.profile == TargetProfile::LinuxKde
            && result.is_err()
            && !self.shutdown_requested
            && (self.kde_modal_active()
                || (target_mode == "main" && self.active_mode.as_deref() != Some("main")))
        {
            // KWin may have closed the popup. Reassert main once and preserve the
            // original command error instead of reopening a bare-key grab.
            self.urgent_exit_mode_to_main();
        } else if matches!(result, Err(PlatformError::Timeout))
            && self.enabled
            && !self.read_only_daemon
            && !self.shutdown_requested
        {
            // A timeout cannot cancel an AppKit block or KWin popup. Queue the committed
            // mode behind it and invalidate both earlier registrations.
            if let Some(mode) = self.active_mode.clone() {
                self.reassert_bindings(&mode);
            }
        }
        result
    }

    fn resume_suspended_rpc(
        &mut self,
        token: CommandToken,
        result: Result<RpcPayload, PlatformError>,
    ) {
        if let Some(bg_kind) = self.pending_bg_rpc_tokens.remove(&token) {
            self.handle_background_rpc_result(token, bg_kind, result);
            return;
        }
        let Some(mut tx) = self.active_tx.take() else {
            log_unmatched_rpc_result(&result);
            return;
        };
        let Some(rpc) = tx.suspended.take() else {
            log_unmatched_rpc_result(&result);
            self.active_tx = Some(tx);
            return;
        };
        let matches_token = rpc.token == token
            || matches!(&rpc.kind, PendingRpcKind::CloseBatch { remaining, .. } if remaining.contains_key(&token));
        if !matches_token {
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

        if let PendingRpcKind::CloseBatch {
            mut remaining,
            mut any_failed,
        } = rpc.kind
        {
            if let Some(wk) = remaining.remove(&token) {
                if !matches!(result, Ok(RpcPayload::CloseDispatched { closed: true })) {
                    self.world.clear_pending_transition(wk);
                    any_failed = true;
                }
                if !remaining.is_empty() {
                    tx.suspended = Some(SuspendedRpc {
                        token: rpc.token,
                        kind: PendingRpcKind::CloseBatch {
                            remaining,
                            any_failed,
                        },
                        deadline: rpc.deadline,
                        pid_hint: rpc.pid_hint,
                    });
                    self.active_tx = Some(tx);
                    return;
                }
            } else {
                // Deadline timeout on the batch sentinel token: clear every remaining window.
                for wk in remaining.into_values() {
                    self.world.clear_pending_transition(wk);
                }
                any_failed = true;
            }
            if any_failed {
                record_cmd_output(
                    &mut tx,
                    ExitCode::Error.as_i32(),
                    "",
                    "Failed to close one or more windows",
                );
            } else {
                record_cmd_output(&mut tx, 0, "", "");
            }
            self.active_tx = Some(tx);
            return;
        }

        let mut result = result;
        if let (
            TargetProfile::MacOs | TargetProfile::LinuxKde,
            PendingRpcKind::SetActiveMode { target_mode },
        ) = (self.profile, &rpc.kind)
        {
            // A queued KWin ACK can arrive before the deadline sweep.
            if self.profile == TargetProfile::LinuxKde && self.now >= rpc.deadline {
                result = Err(PlatformError::Timeout);
            }
            result = self.finish_native_registration(token, target_mode, result);
        }
        if let (TargetProfile::LinuxGnome, PendingRpcKind::SetActiveMode { target_mode }) =
            (self.profile, &rpc.kind)
        {
            // Lane 1 drains queued replies before the regular deadline sweep.
            if self.now >= rpc.deadline {
                result = Err(PlatformError::Timeout);
            }
            let commit = self.latest_bindings_token == Some(token)
                && matches!(&result, Ok(RpcPayload::BindingsApplied { mode, .. }) if mode == target_mode);
            let current = self.backend.finish_foreground_bindings(token, commit);
            if result.is_ok() && !(current && commit) {
                result = Err(PlatformError::OsError("Mode command superseded".into()));
            }
        }
        self.apply_rpc_payload(&mut tx, rpc.kind, result);
        self.active_tx = Some(tx);
    }

    fn gnome_pointer_origin(&self) -> Option<GnomePointerOrigin> {
        self.gnome_retries
            .epoch
            .filter(|_| {
                self.async_gnome() && !self.gnome_retry_frozen() && self.active_user_drag.is_none()
            })
            .map(|epoch| GnomePointerOrigin {
                epoch,
                plan_id: self.plan_id,
                topology: self.topology_epoch,
                generation: self.gnome_retries.pointer_generation,
            })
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
                if self.profile == TargetProfile::LinuxX11 {
                    self.append_x11_debug(handle, &mut out);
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
                    gnome_origin,
                },
                Ok(RpcPayload::PointerPosition(pt)),
            ) => {
                if self.async_gnome()
                    && (gnome_origin.is_none() || gnome_origin != self.gnome_pointer_origin())
                {
                    record_cmd_output(tx, ExitCode::Error.as_i32(), "", "Pointer query superseded");
                    return;
                }
                self.last_pointer_pos = (!self.async_gnome()).then_some(pt);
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
        self.sync_tray_state();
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
                    PendingRpcKind::SetActiveMode { .. }
                        if self.profile == TargetProfile::LinuxGnome =>
                    {
                        self.backend.finish_foreground_bindings(rpc.token, false);
                    }
                    PendingRpcKind::CloseWindow { window_key }
                    | PendingRpcKind::SetNativeWindowState { window_key, .. } => {
                        self.world.clear_pending_transition(window_key);
                    }
                    PendingRpcKind::CloseBatch { remaining, .. } => {
                        for wk in remaining.into_values() {
                            self.world.clear_pending_transition(wk);
                        }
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

    fn restore_fullscreen(&mut self, wk: WindowKey, ws: WorkspaceKey, policy: MruPolicy) {
        let placement = restored_placement_for(&self.world, wk, ws);
        // AeroSpace a35cf19 MacWindow.swift:247 unbinds the fullscreen leaf
        // before looking up the remaining MRU leaf. Never cache a parent across
        // a Space transition: normalization can remove or reparent it.
        let insertion = (self.profile == TargetProfile::MacOs
            && matches!(placement, WindowPlacement::Tiling { .. }))
        .then(|| fullscreen_insertion(&self.world, wk, ws))
        .flatten();
        if let Some((parent, index)) = insertion {
            self.world.set_window_placement(
                wk,
                WindowPlacement::Tiling { parent },
                Some(index),
                policy,
            );
            return;
        }
        self.world.set_window_placement(wk, placement, None, policy);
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
                let forget_hidden = !self.native_fullscreen_is_wm_managed()
                    || self.world.is_workspace_visible(cur_ws);
                Some((
                    forget_hidden,
                    false,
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
                    true,
                    restored_placement_for(&self.world, window_key, cur_ws),
                    MruPolicy::PreservePosition,
                ))
            }
            _ => None,
        };
        if let Some((forget_hidden, clear_geo_fsm, placement, mru)) = next {
            if matches!(
                placement,
                WindowPlacement::NativeFullscreen { .. } | WindowPlacement::NativeMinimized { .. }
            ) {
                self.abort_user_drag_for_handle(live_handle);
            }
            if forget_hidden && self.hidden_handles.remove(&live_handle) {
                self.forget_non_corner(live_handle);
            }
            self.last_dispatched_rects.remove(&live_handle);
            self.last_dispatched_floating.remove(&live_handle);
            if clear_geo_fsm && !self.hidden_handles.contains(&live_handle) {
                self.geometry_fsm.remove_handle(live_handle);
            }
            if matches!(op, NativeWindowStateOp::SetFullscreen(_)) && !active {
                self.restore_fullscreen(window_key, cur_ws, mru);
            } else {
                self.world
                    .set_window_placement(window_key, placement, None, mru);
            }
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
                // Marked X11 minimizes are reduced by their causal handoff, even
                // when the RPC timed out. No late RPC may undo that handoff.
                if !self.x11_lifetimes.contains_key(&handle)
                    || (!matches!(op, NativeWindowStateOp::Minimize)
                        && self.world.windows().get(window_key).is_some_and(|win| {
                            !matches!(win.placement(), WindowPlacement::NativeMinimized { .. })
                        }))
                {
                    self.reconcile_native_window_placement(window_key, handle, op, active);
                }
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
        self.invalidate_unobserved_moves();
        self.emit_layout_plan_inner(false);
    }

    fn invalidate_unobserved_moves(&mut self) {
        // An automatic retry solves the whole desktop. Consuming exhausted
        // siblings there could keep two silent clients retrying forever.
        for handle in std::mem::take(&mut self.unobserved_moves) {
            if matches!(
                self.geometry_fsm.state(handle),
                Some(crate::echo::GeometryState::Idle {
                    last_expected_rect: None
                })
            ) {
                self.last_dispatched_rects.remove(&handle);
            }
        }
    }

    fn arm_focus(
        &mut self,
        target: Option<PlatformWindowHandle>,
        suppress: SmallVec<[PlatformWindowHandle; 8]>,
    ) -> FocusOp {
        self.focus_gen = self.focus_gen.saturating_add(1);
        self.last_dispatched_focus = target;
        if self.profile == TargetProfile::LinuxKde {
            // Do not use an observation from before a hide/restore to
            // suppress reconciliation of an unconfirmed KWin activation.
            self.last_observed_native_focus = None;
        }
        self.focus_fsm
            .arm_focus_plan(target, self.focus_gen, suppress, self.now);
        FocusOp {
            target,
            focus_gen: self.focus_gen,
            raise: true,
        }
    }

    fn mac_show_queued(&self, handle: PlatformWindowHandle) -> bool {
        self.queued_mac_shows
            .get(&handle)
            .is_some_and(|show| !show.claimed.load(Ordering::Acquire))
    }

    // A parked frame cannot settle the unstarted move or clear its timeout
    // clamp. Check drag eligibility before mutating the echo FSM, not after.
    fn ignore_queued_mac_geometry(
        &self,
        handle: PlatformWindowHandle,
        before_show: bool,
        drag: bool,
    ) -> bool {
        (before_show || self.mac_show_queued(handle))
            && !(drag
                && self
                    .world
                    .window_by_handle(handle)
                    .is_some_and(|wk| self.can_drag(wk)))
    }

    fn take_mac_show(&mut self, handle: PlatformWindowHandle) -> Option<MacPark> {
        let queued = self.queued_mac_shows.remove(&handle)?;
        (!queued.claimed.swap(true, Ordering::AcqRel)).then_some(queued.park)
    }

    fn reclaim_mac_shows(&mut self) {
        for (handle, queued) in std::mem::take(&mut self.queued_mac_shows) {
            if !queued.claimed.swap(true, Ordering::AcqRel) {
                self.hidden_handles.insert(handle);
                self.mac_parks.insert(handle, queued.park);
            }
        }
    }

    // Reclaim before computing hide targets: refreshing the visible layout may
    // already have changed the model frame. The original hide may itself have
    // been superseded before WAL submission, so a pending carry must run alone.
    fn reclaim_reversed_mac_shows(&mut self, tx_gen: u64) {
        let reversed: Vec<_> = self
            .queued_mac_shows
            .keys()
            .copied()
            .filter(|&handle| {
                self.world
                    .window_by_handle(handle)
                    .and_then(|wk| self.world.window_workspace(wk))
                    .is_some_and(|ws| !self.world.is_workspace_visible(ws))
            })
            .collect();
        for handle in reversed {
            if let Some(park) = self.take_mac_show(handle) {
                self.hidden_handles.insert(handle);
                self.geometry_fsm.on_hide(handle, tx_gen);
                self.last_dispatched_rects.remove(&handle);
                self.last_dispatched_floating.remove(&handle);
                self.mac_geometry_generation.remove(&handle);
                self.mac_parks.insert(handle, park);
            }
        }
    }

    fn carry_mac_shows(&mut self, diff: &mut LayoutDiffBatch) -> bool {
        let mut carried = false;
        // A real move (including the 350ms retry) already has a new generation.
        for op in &mut diff.show_and_move {
            if let Some(park) = self.take_mac_show(op.handle) {
                op.unhide = true;
                self.mac_parks.insert(op.handle, park);
                carried = true;
            }
        }
        for op in diff.mac_replacements.drain(..) {
            if let Some(park) = self.take_mac_show(op.handle) {
                // The claim, not the echo FSM, authorizes this already-budgeted
                // attempt. Only an active deadline needs a new expected generation.
                self.geometry_fsm.transfer_queued_show(&op);
                self.last_dispatched_rects.insert(op.handle, op.target_rect);
                self.last_dispatched_floating
                    .insert(op.handle, op.is_floating);
                self.mac_parks.insert(op.handle, park);
                diff.show_and_move.push(op);
                carried = true;
            }
        }
        carried
    }

    fn needs_show_epoch_refresh(&self, diff: &LayoutDiffBatch) -> bool {
        diff.mac_replacements.iter().any(|op| {
            self.last_dispatched_rects.get(&op.handle) != Some(&op.target_rect)
                || self
                    .mac_geometry_generation
                    .get(&op.handle)
                    .is_some_and(|&(_, epoch)| epoch != self.topology_epoch)
        }) || diff.retry_shows.iter().any(|(_, op)| {
            self.pending_native_shows
                .get(&op.handle)
                .is_some_and(|&(_, epoch)| epoch != self.topology_epoch)
        })
    }

    fn carry_pending_hides(&mut self, diff: &mut LayoutDiffBatch, tx_gen: u64) {
        for (op, entry) in diff.carry_hides.drain(..) {
            self.geometry_fsm.on_hide(op.handle, tx_gen);
            if diff.suppress_focus_from_hiding.len() < 8 {
                diff.suppress_focus_from_hiding.push(op.handle);
            }
            diff.hides.push(op);
            diff.recovery_entries.push(entry);
        }
    }

    fn emit_layout_plan_inner(&mut self, retry_hide: bool) {
        self.solve_layout(retry_hide, false);
    }

    fn solve_layout(&mut self, retry_hide: bool, refreshing: bool) {
        if !self.enabled || (self.async_gnome() && self.gnome_retry_frozen()) {
            return;
        }
        if self.profile == TargetProfile::LinuxX11
            && !self.sync_plan_execution
            && self.world.is_lock_frozen()
        {
            return;
        }
        let interrupted = std::mem::take(&mut self.x11_handoffs.interrupted_hides);
        let retry_hide = retry_hide || interrupted;
        self.world.refresh_model();
        self.update_prev_live_focus();
        if self.mac_without_display() {
            self.pending_warp_pointer = None;
            return;
        }
        self.tx_gen = self.tx_gen.saturating_add(1);
        let tx_gen = self.tx_gen;
        self.reclaim_reversed_mac_shows(tx_gen);
        let mut diff = self.collect_layout_diff(tx_gen, retry_hide, refreshing);

        let desired_focus = self
            .world
            .global_focus()
            .window
            .and_then(|wk| self.world.windows().get(wk))
            .filter(|w| !matches!(w.placement(), WindowPlacement::NativeHiddenApp { .. }))
            .and_then(aero_core::WindowNode::platform_handle);
        let mut carried_mac = false;
        if retry_hide
            || !diff.show_and_move.is_empty()
            || !diff.hides.is_empty()
            || desired_focus != self.last_dispatched_focus
            || self.pending_warp_pointer.is_some()
            || self.needs_show_epoch_refresh(&diff)
        {
            carried_mac = !self.queued_mac_shows.is_empty() && self.carry_mac_shows(&mut diff);
            self.carry_pending_hides(&mut diff, tx_gen);
            self.carry_x11_hides(&mut diff, tx_gen, retry_hide);
            for (request, op) in diff.retry_shows {
                if request.is_none_or(|req| self.geometry_fsm.prepare_set_frame(req)) {
                    diff.show_and_move.push(op);
                }
            }
        }
        let focus_op = if desired_focus.is_some_and(|h| diff.held_transfers.contains(&h)) {
            None
        } else if desired_focus != self.last_dispatched_focus
            || carried_mac
            || !diff.hides.is_empty()
            || diff
                .show_and_move
                .iter()
                .any(|op| self.pending_native_shows.contains_key(&op.handle))
        {
            Some(self.arm_focus(desired_focus, diff.suppress_focus_from_hiding.clone()))
        } else {
            None
        };

        let warp_pointer = self.pending_warp_pointer.take();
        if let Some(p) = warp_pointer {
            // Admission can still fail; only a new observation can locate the pointer.
            self.last_pointer_pos = (!self.async_gnome()).then_some(p);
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
            x11_show_lifetimes: Vec::new(),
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
        self.dispatch_built_plan(plan, diff.gnome_shows);
    }

    fn append_x11_debug(&self, handle: PlatformWindowHandle, out: &mut String) {
        if self.world.is_lock_frozen() {
            out.push_str(if self.unlock_prune_deadline.is_some() {
                "\nx11_session: grace"
            } else {
                "\nx11_session: locked"
            });
        }
        self.coordinator.append_wal_timings(handle, out);
        let _ = write!(
            out,
            "\nx11_plan: {:?} pending_hide={:?} retry={:?}",
            self.handle_last_plan_id.get(&handle),
            self.pending_x11_hides.get(&handle),
            self.x11_wal_retries.get(&handle)
        );
        if let Some((plan, seq, kind)) = self.last_x11_wal_failure {
            let _ = write!(
                out,
                "\nx11_last_wal_error: plan={plan} seq={seq} failure={kind:?}"
            );
        }
    }

    fn defer_x11_hide(&self, handle: PlatformWindowHandle, timer: bool) -> bool {
        let Some(retry) = self.x11_wal_retries.get(&handle) else {
            return false;
        };
        // Exhaustion stops automatic retries, not independently required plans.
        self.world.is_lock_frozen()
            || (timer
                && (matches!(retry, StorageRetry::Exhausted)
                    || retry.deadline().is_some_and(|at| self.now < at)))
    }

    fn carry_x11_hides(&mut self, diff: &mut LayoutDiffBatch, tx_gen: u64, timer: bool) {
        // Failed first attempts roll back optimistic membership. Rebuild
        // those from the same live model as superseded, uncertain hides.
        let rolled_back = self
            .x11_wal_retries
            .keys()
            .filter(|h| !self.pending_x11_hides.contains_key(h));
        for &handle in self.pending_x11_hides.keys().chain(rolled_back) {
            if self.x11_handoffs.outstanding.contains_key(&handle)
                || self.x11_handoffs.blocked_hides.contains_key(&handle)
                || self.defer_x11_hide(handle, timer)
            {
                continue;
            }
            let Some(wk) = self.world.window_by_handle(handle) else {
                continue;
            };
            let win = &self.world.windows()[wk];
            if (!self.hidden_handles.contains(&handle)
                && !self.x11_wal_retries.contains_key(&handle))
                || !win.is_focusable_inhabited()
                || win.is_pending_native_transition()
                || self
                    .world
                    .window_workspace(wk)
                    .is_none_or(|ws| self.world.is_workspace_visible(ws))
            {
                continue;
            }
            let restore_rect = win.safe_restore_rect();
            self.hidden_handles.insert(handle);
            self.geometry_fsm.on_hide(handle, tx_gen);
            if diff.suppress_focus_from_hiding.len() < 8 {
                diff.suppress_focus_from_hiding.push(handle);
            }
            diff.hides.push(WindowHideOp {
                handle,
                tx_gen,
                topology_epoch: self.topology_epoch,
                method: HideMethod::X11Unmap,
                corner_attempt: None,
                resize_park: None,
                park_position: None,
                restore_rect,
            });
            diff.recovery_entries.push(RecoveryEntry {
                handle,
                pid: win.pid,
                process_start_time: win.process_start_time,
                restore_rect,
                parked_corner_pos: None,
                hide_method: HideMethod::X11Unmap,
                parked_size: None,
                taskbar_removed: false,
            });
        }
    }

    fn retire_provisional_kwin_show(&mut self, handle: PlatformWindowHandle, tx_gen: u64) {
        // The offered show staged after the earlier hide. If that hide was
        // canceled, no release token exists. Never prune on geometry alone.
        if self.kwin_generation.get(&handle) == Some(&tx_gen)
            && self.pending_native_shows.get(&handle) == Some(&(tx_gen, self.topology_epoch))
            && self.coordinator.kwin_receipts()
            && self.coordinator.kwin_identity(handle).is_none()
        {
            self.pending_native_shows.remove(&handle);
        }
    }

    fn handle_show_readback(&mut self, outcome: &ApplyOutcome) {
        let (ApplyOutcome::Applied {
            handle,
            tx_gen,
            observed_rect: observed,
        }
        | ApplyOutcome::Clamped {
            handle,
            tx_gen,
            observed_rect: observed,
            ..
        }) = *outcome
        else {
            return;
        };
        if self.profile == TargetProfile::MacOs {
            self.confirm_native_show(
                handle,
                tx_gen,
                crate::coordinator::ShowEvidence::Corner(observed),
            );
        } else {
            self.retire_provisional_kwin_show(handle, tx_gen);
        }
    }

    /// Enable the isolated oversized portrait-window trial.
    pub fn enable_experimental_minimize(&mut self) {
        self.experimental_minimize = true;
    }

    fn confirm_kwin_restore(&mut self, handle: PlatformWindowHandle, tx_gen: u64, hide_gen: u64) {
        if !self.coordinator.kwin_receipts()
            || self.kwin_generation.get(&handle) != Some(&tx_gen)
            || self.hidden_handles.contains(&handle)
        {
            return;
        }
        let Some(expected) =
            self.coordinator
                .pending_kwin_hide(handle, tx_gen, self.topology_epoch)
        else {
            return;
        };
        let Some(wk) = self.world.window_by_handle(handle) else {
            return;
        };
        // A refused repeat hide can leave the live registration
        // with an older token. Replaying the show cannot fix it.
        if hide_gen != 0 && hide_gen <= expected {
            self.pending_native_shows.remove(&handle);
        }
        if hide_gen == expected {
            let win = &self.world.windows()[wk];
            self.confirm_native_show(
                handle,
                tx_gen,
                crate::coordinator::ShowEvidence::KWinRestored {
                    hide_gen,
                    pid: win.pid,
                    start: win.process_start_time,
                },
            );
        }
    }

    fn confirm_native_show(
        &mut self,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        evidence: crate::coordinator::ShowEvidence,
    ) {
        if !matches!(evidence, crate::coordinator::ShowEvidence::Minimized)
            && (self.hidden_handles.contains(&handle)
                || !self
                    .coordinator
                    .awaits_show(handle, (tx_gen, self.topology_epoch)))
        {
            return;
        }
        self.wal_seq = self.wal_seq.saturating_add(1);
        let receipt = crate::coordinator::ShowReceipt {
            handle,
            tx_gen,
            topology_epoch: self.topology_epoch,
            evidence,
            monitors: self.wal_monitor_entries(),
            wal_seq: self.wal_seq,
            now_ms: self.now.0 / 1_000,
        };
        if self.sync_plan_execution {
            self.coordinator.confirm_show(receipt);
        } else {
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::ConfirmShow(receipt));
        }
    }

    #[allow(clippy::too_many_lines)]
    fn collect_layout_diff(
        &mut self,
        tx_gen: u64,
        retry_hide: bool,
        refreshing: bool,
    ) -> LayoutDiffBatch {
        let hide_method = hide_method_for_profile(self.profile);
        let resume_shows =
            !self.gnome_retry_frozen() && std::mem::take(&mut self.gnome_retries.resume_shows);
        let wm_manages_native_fs = self.native_fullscreen_is_wm_managed();
        let async_configure = self
            .backend
            .capabilities()
            .contains(BackendCapabilities::ASYNC_CONFIGURE);
        let mut diff = LayoutDiffBatch::default();

        let mut win_keys: Vec<WindowKey> = self.world.windows().keys().collect();
        win_keys.sort_by_key(|&wk| self.world.windows()[wk].id);

        for wk in win_keys {
            let win = &self.world.windows()[wk];
            if self.async_gnome()
                && matches!(win.placement(), WindowPlacement::NativeMinimized { .. })
            {
                if let Some(handle) = win.platform_handle() {
                    self.forget_gnome_intent(handle);
                }
                continue;
            }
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
            let tol = self.tolerance_for_handle(Some(handle));

            if visible {
                self.x11_handoffs.blocked_hides.remove(&handle);
                self.x11_wal_retries.remove(&handle);
                self.kwin_wal_retries.remove(&handle);
                if self.async_gnome() {
                    self.gnome_retries.pending.remove(&handle);
                    self.gnome_retries.deadlines.remove(&handle);
                    self.handle_last_plan_id.remove(&handle);
                }
                let (target_rect, is_floating, is_native_fullscreen) = match win.placement() {
                    WindowPlacement::Tiling { .. } => (
                        win.last_physical_rect.unwrap_or(win.last_restore_rect),
                        false,
                        false,
                    ),
                    WindowPlacement::Floating { .. } => (
                        win.floating_rect.unwrap_or(win.last_restore_rect),
                        true,
                        false,
                    ),
                    WindowPlacement::NativeFullscreen { .. } if wm_manages_native_fs => {
                        (mon_info.rect, false, true)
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
                let gnome_retry = self
                    .gnome_retries
                    .restore
                    .get(&handle)
                    .copied()
                    .filter(|_| {
                        !was_hidden && !self.gnome_retry_frozen() && self.tracks_gnome_hide(handle)
                    });
                let retry =
                    self.pending_native_shows.contains_key(&handle) || gnome_retry.is_some();
                let move_required =
                    prev_rect != Some(target_rect) || prev_floating != Some(is_floating);
                let changed = was_hidden || (retry && resume_shows) || move_required;
                if gnome_retry.is_some() {
                    diff.gnome_shows.insert(
                        handle,
                        GnomeShowGuard {
                            pid: win.pid,
                            start: win.process_start_time,
                            move_required,
                        },
                    );
                }
                if self.experimental_minimize
                    && changed
                    && !is_floating
                    && !was_hidden
                    && prev_rect.is_none_or(|r| !mon_info.rect.contains_rect(r))
                    && let Some(p) = self.mac_parks.values_mut().find(|p| {
                        p.op.method == HideMethod::MacMinimizePending
                            && mon_info.rect.contains_rect(p.op.restore_rect)
                            && self.now < p.transfer_deadline
                            && p.op.topology_epoch == self.topology_epoch
                            && self.world.window_by_handle(p.op.handle).is_some_and(|k| {
                                k != wk
                                    && self.world.windows()[k].pid == win.pid
                                    && self
                                        .world
                                        .window_workspace(k)
                                        .is_some_and(|ws| !self.world.is_workspace_visible(ws))
                            })
                    })
                {
                    p.held = true;
                    diff.held_transfers.push(handle);
                    continue;
                }
                let queued_mac = self.mac_show_queued(handle)
                    && (!changed
                        || matches!(self.geometry_fsm.state(handle),
                        Some(crate::echo::GeometryState::Clamped { last_req_rect, .. })
                        if crate::echo::rects_within_tolerance(*last_req_rect, target_rect, tol)));
                if changed || retry || queued_mac {
                    let request = SetFrameRequest {
                        handle,
                        tx_gen,
                        req_rect: target_rect,
                        prev_rect,
                        cross_dpi: false,
                        async_configure,
                        tolerance: tol,
                        now: self.now,
                    };
                    let mut op = WindowShowMoveOp {
                        handle,
                        tx_gen,
                        topology_epoch: self.topology_epoch,
                        unhide: was_hidden || retry || queued_mac,
                        target_rect,
                        is_floating,
                        is_native_fullscreen,
                        cross_dpi_move: false,
                    };
                    if queued_mac {
                        diff.mac_replacements.push(op);
                    } else if let Some(generation) = gnome_retry.filter(|_| !move_required) {
                        // Only one copy can run. Keep its original geometry generation
                        // so a filtered duplicate cannot invalidate the real response.
                        if matches!(
                            self.geometry_fsm.state(handle),
                            Some(crate::echo::GeometryState::UserManipulating)
                        ) {
                            continue;
                        }
                        op.tx_gen = generation;
                        if resume_shows {
                            diff.show_and_move.push(op);
                        } else if matches!(
                            self.geometry_fsm.state(handle),
                            Some(crate::echo::GeometryState::Applying { expected_gen, .. })
                                if *expected_gen == generation
                        ) {
                            // Supersession may carry an in-flight show. Focus
                            // and sibling retries cannot revive expired work.
                            diff.retry_shows.push((None, op));
                        }
                    } else if !changed {
                        diff.retry_shows.push((Some(request), op));
                    } else if (was_hidden
                        && self.profile == TargetProfile::MacOs
                        && self.geometry_fsm.transfer_queued_show(&op))
                        || self.geometry_fsm.prepare_set_frame(request)
                    {
                        self.hidden_handles.remove(&handle);
                        self.last_dispatched_rects.insert(handle, target_rect);
                        self.last_dispatched_floating.insert(handle, is_floating);
                        diff.show_and_move.push(op);
                    }
                }
            } else if (matches!(
                win.placement(),
                WindowPlacement::Tiling { .. } | WindowPlacement::Floating { .. }
            ) || (wm_manages_native_fs
                && matches!(win.placement(), WindowPlacement::NativeFullscreen { .. })))
                && (!self.hidden_handles.contains(&handle)
                    || self.mac_parks.contains_key(&handle)
                    || self.coordinator.kwin_receipts()
                    || self.gnome_retries.pending.contains_key(&handle)
                    || (self.async_gnome()
                        && self
                            .gnome_retries
                            .deadlines
                            .get(&handle)
                            .is_some_and(|retry| retry.deadline().is_some())))
                && !win.is_pending_native_transition()
            {
                let already_hidden = self.hidden_handles.contains(&handle);
                let carry_kwin = already_hidden
                    && self.coordinator.kwin_receipts()
                    && self
                        .kwin_generation
                        .get(&handle)
                        .is_some_and(|&generation| {
                            !self.coordinator.kwin_hide_staged(handle, generation)
                        });
                if already_hidden && self.coordinator.kwin_receipts() && !carry_kwin {
                    continue;
                }
                if self.async_gnome()
                    && (self.gnome_retry_frozen()
                        || (!self.gnome_retries.pending.contains_key(&handle)
                            && self
                                .gnome_retries
                                .deadlines
                                .get(&handle)
                                .is_some_and(|retry| match retry {
                                    StorageRetry::Scheduled(at) => refreshing && self.now < *at,
                                    StorageRetry::TimeoutScheduled(at) => self.now < *at,
                                    _ => true,
                                })))
                {
                    continue;
                }
                if self.x11_handoffs.outstanding.contains_key(&handle)
                    && let Some(&token) = self.x11_lifetimes.get(&handle)
                {
                    self.x11_handoffs.blocked_hides.insert(handle, token);
                    continue;
                }
                if self.x11_handoffs.blocked_hides.contains_key(&handle) {
                    continue;
                }
                let prior = self.mac_parks.get(&handle);
                // Retried intents cannot by themselves turn a no-op refresh
                // into another plan. carry_x11_hides handles them if due.
                if self.x11_wal_retries.contains_key(&handle) {
                    continue;
                }
                if self.kwin_wal_retries.get(&handle).is_some_and(|retry| {
                    self.world.is_lock_frozen()
                        || (!carry_kwin
                            && (!retry_hide || retry.deadline().is_none_or(|at| self.now < at)))
                }) {
                    continue;
                }
                if self.profile == TargetProfile::MacOs && self.world.is_lock_frozen() {
                    continue;
                }
                if prior.is_some_and(|p| {
                    p.state == MacHideState::Settled
                        && !p.shrank
                        && p.op.topology_epoch == self.topology_epoch
                }) {
                    continue;
                }
                let restore_rect =
                    prior.map_or_else(|| win.safe_restore_rect(), |p| p.op.restore_rect);
                let oversized = self.profile == TargetProfile::MacOs
                    && matches!(win.placement(), WindowPlacement::Tiling { .. })
                    && self.last_dispatched_rects.contains_key(&handle)
                    && mon_info.work_area.contains_rect(restore_rect)
                    && self.world.monitor_order().len() > 1
                    && self.world.monitor_order().iter().all(|&m| {
                        let area = self.world.monitors()[m].info.work_area;
                        m == self.world.workspaces()[ws].monitor()
                            || area.width < restore_rect.width
                            || area.height < restore_rect.height
                    });
                let hide_method = if let Some(p) = prior {
                    if p.op.method == HideMethod::MacMinimizePending
                        && p.state == MacHideState::Settled
                    {
                        continue;
                    }
                    p.op.method
                } else if self.experimental_minimize && oversized {
                    HideMethod::MacMinimizePending
                } else {
                    hide_method
                };
                let mut park_size = None;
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
                    let resize = prior.map_or(
                        oversized && win.manageability == Manageability::Managed,
                        |p| p.op.resize_park.is_some(),
                    );
                    if let Some(target) = resize
                        .then(|| {
                            self.backend
                                .plan_resized_park(&all_monitors, restore_rect, &win.app_id)
                        })
                        .flatten()
                    {
                        park_size = Some(aero_platform::Size::new(target.width, target.height));
                        Some(Point::new(target.x, target.y))
                    } else if prior.is_some_and(|p| p.op.resize_park.is_some()) {
                        // Never downgrade an existing fitted hide to an unguarded
                        // position write when the built-in target disappears.
                        continue;
                    } else {
                        Some(
                            self.backend
                                .plan_corner_park_position(
                                    mon_info,
                                    &all_monitors,
                                    win_size,
                                    &win.app_id,
                                    prior.is_some_and(|p| p.shrank),
                                )
                                .unwrap_or_else(|| {
                                    Point::new(
                                        mon_info.work_area.right().saturating_sub(1),
                                        mon_info.work_area.bottom().saturating_sub(1),
                                    )
                                }),
                        )
                    }
                } else {
                    None
                };
                let win_pid = win.pid;
                let win_process_start_time = win.process_start_time;
                let mut op = WindowHideOp {
                    handle,
                    tx_gen,
                    topology_epoch: self.topology_epoch,
                    method: hide_method,
                    park_position: park_pos,
                    corner_attempt: self
                        .mac_lifetimes
                        .get(&handle)
                        .filter(|_| {
                            hide_method == HideMethod::CornerPark
                                && park_size.is_none()
                                && self.world.monitors().len() > 1
                        })
                        .map(|lifetime| aero_platform::backend::CornerAttempt {
                            pid: win_pid,
                            process_start_time: win_process_start_time,
                            lifetime: lifetime.clone(),
                            write: aero_platform::backend::OneShotPermit::default(),
                        }),
                    resize_park: park_size.map(|size| aero_platform::backend::ResizePark {
                        size,
                        pid: win_pid,
                        process_start_time: win_process_start_time,
                        previous: prior.and_then(|p| {
                            let old = p.op.resize_park?;
                            if p.state != MacHideState::Settled {
                                return old.previous;
                            }
                            let pos = p.op.park_position?;
                            Some(Rect::new(pos.x, pos.y, old.size.width, old.size.height))
                        }),
                    }),
                    restore_rect,
                };
                let entry = RecoveryEntry {
                    handle,
                    pid: win_pid,
                    process_start_time: win_process_start_time,
                    restore_rect,
                    parked_corner_pos: park_pos,
                    hide_method,
                    parked_size: park_size,
                    taskbar_removed: hide_method == HideMethod::Win32Cloak,
                };
                // Only ride along with a successor that would otherwise
                // supersede this queued hide, never start a plan for it.
                if carry_kwin
                    || matches!(
                        self.gnome_retries.pending.get(&handle),
                        Some(PendingGnomeHide::InFlight(_))
                    )
                {
                    diff.carry_hides.push((op, entry));
                    continue;
                }
                if let Some(p) = prior
                    && p.op.topology_epoch == self.topology_epoch
                    && p.op.park_position == park_pos
                    && p.op.resize_park.map(|r| r.size) == park_size
                {
                    // Same target and epoch: preserve identity and write budget.
                    op.corner_attempt.clone_from(&p.op.corner_attempt);
                    match p.state {
                        MacHideState::Settled => continue,
                        MacHideState::InFlight => {
                            diff.carry_hides.push((op, entry));
                            continue;
                        }
                        // No live hide remains to carry. Dispatch even if
                        // nothing else in this solve changed.
                        MacHideState::Interrupted => {}
                    }
                }
                self.abort_user_drag_for_handle(handle);
                self.hidden_handles.insert(handle);
                self.geometry_fsm.on_hide(handle, tx_gen);
                if diff.suppress_focus_from_hiding.len() < 8 {
                    diff.suppress_focus_from_hiding.push(handle);
                }
                diff.hides.push(op);
                diff.recovery_entries.push(entry);
            }
        }
        diff
    }

    fn take_disable_restore_handles(&mut self) -> BTreeSet<PlatformWindowHandle> {
        self.gnome_retries.resume_shows = false;
        self.gnome_retries.pending.clear();
        self.gnome_retries.deadlines.clear();
        if self.async_gnome() {
            self.fence_gnome_hides();
        }
        let handles: BTreeSet<_> = self
            .hidden_handles
            .iter()
            .chain(self.pending_native_shows.keys())
            .chain(self.gnome_retries.restore.keys())
            .copied()
            .filter(|&h| {
                !self.async_gnome()
                    || (self.tracks_gnome_hide(h)
                        && self.world.window_by_handle(h).is_some_and(|wk| {
                            !matches!(
                                self.world.windows()[wk].placement(),
                                WindowPlacement::NativeMinimized { .. }
                            )
                        }))
            })
            .collect();
        self.gnome_retries.restore.clear();
        if self.async_gnome() {
            self.hidden_handles.clear();
        }
        handles
    }

    pub(super) fn emit_enable_off_unhide_plan(&mut self) {
        self.reclaim_mac_shows();
        if self.mac_without_display() {
            return;
        }
        // Enabled tray recovery must not consume hidden intent during lock.
        // Disabled compensation still collects obligations for unlock.
        if self.enabled && self.async_gnome() && self.gnome_retry_frozen() {
            return;
        }
        self.fence_x11_hides();
        self.x11_handoffs.interrupted_hides = false;
        self.x11_handoffs.activations.clear();
        self.x11_handoffs.deferred.clear();
        self.x11_handoffs.blocked_hides.clear();
        self.x11_wal_retries.clear();
        self.kwin_wal_retries.clear();
        let handles = self.take_disable_restore_handles();
        if self.async_gnome() && !self.enabled {
            for h in handles {
                self.gnome_retries
                    .obligations
                    .entry(h)
                    .or_insert(GnomeRestore::Owned);
            }
            if self.gnome_retries.epoch.is_some() && !self.gnome_retries.obligations.is_empty() {
                self.gnome_retries.refresh_deadline = Some(self.now.saturating_add_us(500_000));
            }
            if self.gnome_retry_frozen() {
                return;
            }
            self.dispatch_disable_handles(self.gnome_disable_handles(), false);
        } else {
            self.dispatch_disable_handles(handles, false);
        }
    }

    fn gnome_disable_handles(&self) -> BTreeSet<PlatformWindowHandle> {
        self.gnome_retries
            .obligations
            .iter()
            .filter_map(|(&h, &evidence)| {
                (evidence == GnomeRestore::Owned
                    && self.tracks_gnome_hide(h)
                    && self.world.window_by_handle(h).is_some_and(|wk| {
                        let w = &self.world.windows()[wk];
                        !w.is_pending_native_transition()
                            && !matches!(w.placement(), WindowPlacement::NativeMinimized { .. })
                    }))
                .then_some(h)
            })
            .collect()
    }

    // During fallback, model layout may have overwritten last_restore_rect.
    // Fit the original park frame to the physical workspace on deferred disable.
    fn adopted_park_rect(&self, handle: PlatformWindowHandle, wk: WindowKey) -> Option<Rect> {
        let mut rect = self.mac_parks.get(&handle)?.op.restore_rect;
        let ws = self.world.window_workspace(wk)?;
        let monitor = self.world.workspaces()[ws].monitor();
        let area = self.world.monitors()[monitor].info.work_area;
        rect.width = rect.width.min(area.width);
        rect.height = rect.height.min(area.height);
        rect.x = rect
            .x
            .clamp(area.x, area.right().saturating_sub(rect.width).max(area.x));
        rect.y = rect.y.clamp(
            area.y,
            area.bottom().saturating_sub(rect.height).max(area.y),
        );
        Some(rect)
    }

    fn dispatch_disable_handles(
        &mut self,
        handles: BTreeSet<PlatformWindowHandle>,
        adopting: bool,
    ) {
        let mut guards = BTreeMap::new();
        self.tx_gen = self.tx_gen.saturating_add(1);
        let tx_gen = self.tx_gen;
        let mut show_and_move = Vec::new();
        for handle in handles {
            if self.async_gnome() && !self.enabled {
                let Some(wk) = self.world.window_by_handle(handle) else {
                    continue;
                };
                let w = &self.world.windows()[wk];
                guards.insert(
                    handle,
                    GnomeShowGuard {
                        pid: w.pid,
                        start: w.process_start_time,
                        move_required: false,
                    },
                );
            }
            let restore_rect =
                self.world
                    .window_by_handle(handle)
                    .map_or(Rect::new(0, 0, 800, 600), |wk| {
                        let win = &self.world.windows()[wk];
                        if adopting && let Some(rect) = self.adopted_park_rect(handle, wk) {
                            return rect;
                        }
                        if matches!(win.placement(), WindowPlacement::NativeFullscreen { .. })
                            && let Some(ws) = self.world.window_workspace(wk)
                        {
                            return self.world.monitors()[self.world.workspaces()[ws].monitor()]
                                .info
                                .rect;
                        }
                        win.last_restore_rect
                    });
            let (is_floating, is_native_fullscreen) =
                self.world
                    .window_by_handle(handle)
                    .map_or((false, false), |wk| {
                        let p = self.world.windows()[wk].placement();
                        (
                            matches!(p, WindowPlacement::Floating { .. }),
                            matches!(p, WindowPlacement::NativeFullscreen { .. }),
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
                is_native_fullscreen,
                cross_dpi_move: false,
            });
        }
        if show_and_move.is_empty() {
            if self.async_gnome() && !self.enabled {
                return;
            }
            self.wal_seq = self.wal_seq.saturating_add(1);
            let monitors = self.wal_monitor_entries();
            let now_ms = self.now.0 / 1_000;
            if self.sync_plan_execution {
                self.coordinator
                    .prune_all_hidden(self.wal_seq, monitors, now_ms);
            } else {
                // Off-Brain serialized WAL prune (zero disk I/O on Brain actor thread, `M1`).
                self.pending_coordinator_ops
                    .push_back(PendingCoordinatorOp::PruneAllHidden {
                        retain_gnome: None,
                        wal_seq: self.wal_seq,
                        monitors,
                        now_ms,
                    });
            }
        } else {
            let plan_id = self.plan_id.saturating_add(1);
            self.wal_seq = self.wal_seq.saturating_add(1);
            let plan = DesiredLayoutPlan {
                x11_show_lifetimes: Vec::new(),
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
            self.dispatch_built_plan(plan, guards);
        }
    }

    fn stamp_x11_lifetimes(&self, plan: &mut DesiredLayoutPlan) {
        if self.profile == TargetProfile::LinuxX11 {
            if let Some(handle) = plan.focus.and_then(|f| f.target)
                && let Some(&token) = self.x11_lifetimes.get(&handle)
            {
                plan.x11_show_lifetimes.push((handle, token));
            }
            for op in &plan.show_and_move {
                if let Some(&token) = self.x11_lifetimes.get(&op.handle) {
                    plan.x11_show_lifetimes.push((op.handle, token));
                }
            }
            for op in &mut plan.hides {
                if let Some(&token) = self.x11_lifetimes.get(&op.handle) {
                    op.method = HideMethod::X11UnmapMarked(token);
                }
            }
            for entry in &mut plan.recovery_entries {
                if let Some(&token) = self.x11_lifetimes.get(&entry.handle) {
                    entry.hide_method = HideMethod::X11UnmapMarked(token);
                }
            }
        }
    }

    fn record_kwin_generations(&mut self, plan: &DesiredLayoutPlan) {
        if !self.async_kde() && !self.coordinator.kwin_receipts() {
            return;
        }
        if self.coordinator.kwin_receipts() {
            for op in &plan.show_and_move {
                if op.unhide || self.pending_native_shows.contains_key(&op.handle) {
                    self.pending_native_shows
                        .insert(op.handle, (op.tx_gen, op.topology_epoch));
                }
            }
            for op in &plan.hides {
                self.pending_native_shows.remove(&op.handle);
                if let Some(retry) = self.kwin_wal_retries.get_mut(&op.handle) {
                    retry.dispatched();
                }
            }
        }
        let shows = plan.show_and_move.iter().map(|op| (op.handle, op.tx_gen));
        let hides = plan.hides.iter().map(|op| (op.handle, op.tx_gen));
        for (handle, generation) in shows.chain(hides) {
            self.kwin_generation.insert(handle, generation);
            // Mouse-up can consume a sample directly, before background drain.
            if self
                .bg_geometry
                .get(&handle)
                .is_some_and(|g| g.generation < generation)
            {
                self.bg_geometry.remove(&handle);
            }
        }
    }

    fn record_mac_generations(&mut self, plan: &DesiredLayoutPlan) {
        if self.profile == TargetProfile::MacOs {
            self.mac_geometry_generation.extend(
                plan.show_and_move
                    .iter()
                    .map(|op| (op.handle, (op.tx_gen, op.topology_epoch))),
            );
            for op in &plan.hides {
                let prior = self.mac_parks.get(&op.handle);
                self.mac_parks.insert(
                    op.handle,
                    MacPark {
                        transfer_deadline: prior.map_or_else(
                            || self.now.saturating_add_us(950_000),
                            |p| p.transfer_deadline,
                        ),
                        held: prior.is_some_and(|p| p.held),
                        op: op.clone(),
                        state: MacHideState::InFlight,
                        shrank: prior.is_some_and(|p| p.shrank),
                    },
                );
            }
            self.mac_geometry_generation.extend(
                plan.hides
                    .iter()
                    .map(|op| (op.handle, (op.tx_gen, op.topology_epoch))),
            );
        }
    }

    fn record_dispatched_shows(
        &mut self,
        plan: &DesiredLayoutPlan,
    ) -> BTreeMap<PlatformWindowHandle, Arc<AtomicBool>> {
        self.queued_mac_shows.clear();
        let mut mac_shows = BTreeMap::new();
        for op in &plan.show_and_move {
            if self.async_gnome() && self.enabled && op.unhide {
                self.gnome_retries.restore.insert(op.handle, op.tx_gen);
            }
            if let Some(mut park) = self.mac_parks.remove(&op.handle)
                && op.unhide
                && !self.sync_plan_execution
            {
                if park.state == MacHideState::InFlight {
                    park.state = MacHideState::Interrupted;
                }
                park.held = false;
                let claimed = Arc::new(AtomicBool::new(false));
                mac_shows.insert(op.handle, Arc::clone(&claimed));
                self.queued_mac_shows
                    .insert(op.handle, QueuedMacShow { claimed, park });
            }
            self.pending_x11_hides.remove(&op.handle);
            self.handle_last_plan_id.insert(op.handle, plan.plan_id);
        }
        mac_shows
    }

    fn dispatch_built_plan(
        &mut self,
        mut plan: DesiredLayoutPlan,
        gnome_shows: BTreeMap<PlatformWindowHandle, GnomeShowGuard>,
    ) {
        let loaded_dispatch = if let Some(probe) = &mut self.loaded {
            if let Some(store) = &self.coordinator.loaded {
                store.record(&plan);
            }
            probe.packet(&plan, self.gnome_retries.epoch, !self.sync_plan_execution)
        } else {
            None
        };
        self.stamp_x11_lifetimes(&mut plan);
        self.record_kwin_generations(&plan);
        self.plan_id = plan.plan_id;
        self.coordinator.mark_latest_plan_id(plan.plan_id);
        self.record_mac_generations(&plan);
        let mac_shows = self.record_dispatched_shows(&plan);
        if self.profile == TargetProfile::LinuxX11 && !self.sync_plan_execution {
            for op in &plan.show_and_move {
                if op.unhide {
                    self.pending_native_shows
                        .insert(op.handle, (op.tx_gen, op.topology_epoch));
                }
            }
            for op in &plan.hides {
                if let Some(retry) = self.x11_wal_retries.get_mut(&op.handle) {
                    retry.dispatched();
                }
                // A superseded show may never have mapped the previously hidden client.
                let retry = self.pending_native_shows.remove(&op.handle).is_some()
                    || self.pending_x11_hides.contains_key(&op.handle);
                self.pending_x11_hides.insert(op.handle, (op.tx_gen, retry));
            }
        }
        if !plan.hides.is_empty() {
            let handles: Vec<PlatformWindowHandle> = plan.hides.iter().map(|h| h.handle).collect();
            for op in &plan.hides {
                let h = op.handle;
                if self.async_gnome() {
                    self.gnome_retries
                        .pending
                        .insert(h, PendingGnomeHide::InFlight(op.tx_gen));
                }
                if let Some(retry) = self.gnome_retries.deadlines.get_mut(&h) {
                    retry.dispatched();
                }
                self.handle_last_plan_id.insert(h, plan.plan_id);
            }
            self.plan_hidden_handles.insert(plan.plan_id, handles);
            while self.plan_hidden_handles.len() > 64 {
                self.plan_hidden_handles.pop_first();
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
            self.pending_coordinator_ops
                .push_back(PendingCoordinatorOp::ExecutePlan(Box::new(
                    DispatchedPlanPacket {
                        mac_shows,
                        #[cfg(target_os = "linux")]
                        kwin_trace_epoch: self.coordinator.kwin_trace_epoch(),
                        x11_retry: self.profile == TargetProfile::LinuxX11
                            && !plan.hides.is_empty()
                            && plan
                                .hides
                                .iter()
                                .all(|op| self.x11_wal_retries.contains_key(&op.handle)),
                        gnome_epoch: self.gnome_retries.epoch,
                        requires_gnome_hello: self.async_gnome(),
                        restore_only: !self.enabled,
                        gnome_shows,
                        loaded_dispatch,
                        plan,
                        monitors,
                        now_ms,
                        after_plan_native_states: Vec::new(),
                    },
                )));
        }
    }

    pub(super) fn wal_monitor_entries(&self) -> Vec<WalMonitorEntry> {
        if self.mac_without_display() {
            return Vec::new();
        }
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

    pub(super) fn update_prev_live_focus(&mut self) {
        let gf = self.world.global_focus();
        let cur = (
            self.world.workspaces()[gf.workspace].name.clone(),
            gf.window.map(|wk| self.world.windows()[wk].id),
        );
        if cur != self.last_known_live_focus {
            let prev = std::mem::replace(&mut self.last_known_live_focus, cur);
            self.prev_live_focus = Some(prev);
        }
    }

    pub(super) fn publish_state_diff_events(&mut self) {
        self.update_prev_live_focus();
        let gf = self.world.global_focus();
        let cur_ws = self.world.workspaces()[gf.workspace].name.clone();
        let cur_wid = gf.window.map(|wk| self.world.windows()[wk].id);
        let cur_mk = self.world.workspaces()[gf.workspace].monitor();
        let cur_mon_id = self.world.monitors()[cur_mk].info.id.clone();
        let cur_mon_name = self.world.monitors()[cur_mk].info.name.clone();
        if cur_ws != self.last_pub_workspace {
            let prev = std::mem::replace(&mut self.last_pub_workspace, cur_ws.clone());
            self.hub.publish(&ServerEvent::FocusedWorkspaceChanged {
                workspace: cur_ws.as_str().to_owned(),
                prev_workspace: prev.as_str().to_owned(),
            });
            if self.enabled
                && !self.read_only_daemon
                && let Some((program, args)) = self.config.exec_on_workspace_change.split_first()
                && !program.is_empty()
            {
                let mut env = self.config.exec.resolved_env.clone();
                for prefix in ["AEROGRID", "AEROSPACE"] {
                    env.insert(
                        format!("{prefix}_FOCUSED_WORKSPACE"),
                        cur_ws.as_str().to_owned(),
                    );
                    env.insert(format!("{prefix}_PREV_WORKSPACE"), prev.as_str().to_owned());
                }
                self.enqueue_exec_job(PendingExecJob::DirectArgv {
                    program: program.clone(),
                    args: args.to_vec(),
                    env,
                });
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
        self.sync_tray_state();
        self.sync_ewmh_desktops();
    }

    fn handle_background_rpc_result(
        &mut self,
        token: CommandToken,
        kind: BgRpcKind,
        result: Result<RpcPayload, PlatformError>,
    ) {
        match kind {
            BgRpcKind::LoginItem => match result {
                Ok(RpcPayload::LoginItemUpdated { .. }) => {
                    if self.login_item_warning.take().is_some() {
                        self.sync_tray_state();
                    }
                }
                Err(err) => {
                    let msg = format!("start-at-login warning: {err}");
                    eprintln!("WARN: {msg}");
                    self.login_item_warning = Some(msg);
                    self.sync_tray_state();
                }
                other => log_unmatched_rpc_result(&other),
            },
            BgRpcKind::SetBindings {
                mode,
                fallback_to_main,
            } => match result {
                Ok(RpcPayload::BindingsApplied { warnings, .. }) => {
                    for warning in warnings {
                        eprintln!("WARN: hotkey binding warning (mode '{mode}'): {warning}");
                    }
                }
                Err(err) => {
                    eprintln!(
                        "WARN: background hotkey binding update failed (mode '{mode}'): {err}"
                    );
                    // Ignore stale failures from superseded binding updates (`R2-M1`)!
                    if Some(token) == self.latest_bindings_token
                        && fallback_to_main
                        && self.enabled
                        && !self.read_only_daemon
                        && self.active_mode.as_deref() == Some(mode.as_str())
                        && mode != "main"
                        && self.config.modes.contains_key("main")
                    {
                        self.urgent_exit_mode_to_main();
                    }
                }
                other => log_unmatched_rpc_result(&other),
            },
        }
    }

    fn max_monitor_scale_ceil(&self) -> i32 {
        let max_scale = self
            .world
            .monitors()
            .values()
            .map(|m| {
                if m.info.scale_factor.is_finite() && m.info.scale_factor > 0.0 {
                    m.info.scale_factor.ceil().clamp(1.0, 16.0)
                } else {
                    1.0
                }
            })
            .fold(1.0_f64, f64::max);
        // Clamped to `[1.0, 16.0]`, so conversion is lossless.
        #[allow(clippy::cast_possible_truncation)]
        {
            max_scale as i32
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
        let extra_xwayland_pad = if handle.is_some_and(|h| self.xwayland_handles.contains(&h)) {
            self.max_monitor_scale_ceil()
        } else {
            0
        };
        geometry_tolerance_px(mon.coord_space, mon.scale_factor, extra_xwayland_pad)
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
        | ApplyOutcome::ParkSizeChanged { handle, .. }
        | ApplyOutcome::ParkUnconfirmed { handle, .. }
        | ApplyOutcome::Hidden { handle, .. }
        | ApplyOutcome::DroppedStaleEpoch { handle, .. }
        | ApplyOutcome::WindowGone { handle, .. }
        | ApplyOutcome::AccessDenied { handle, .. } => Some(*handle),
        ApplyOutcome::HandleRemapped { new_handle, .. } => Some(*new_handle),
        ApplyOutcome::FocusApplied { .. }
        | ApplyOutcome::WalFailed { .. }
        | ApplyOutcome::GnomeHideRejected { .. } => None,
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

fn fullscreen_insertion(
    world: &WorldState,
    returning: WindowKey,
    ws: WorkspaceKey,
) -> Option<(aero_core::ContainerKey, usize)> {
    fn recent_leaf(world: &WorldState, parent: aero_core::ContainerKey) -> Option<TilingChild> {
        world
            .containers()
            .get(parent)?
            .mru_order()
            .iter()
            .find_map(|&child| match child {
                TilingChild::Container(nested) => recent_leaf(world, nested),
                TilingChild::Window(_) => Some(child),
            })
    }

    let workspace = &world.workspaces()[ws];
    // The returning tile promoted its branch before fullscreen. An older
    // floating window in the flat history must not mask that branch. A
    // newly focused float, however, has no tiling parent.
    let recent = *workspace.mru_windows().first()?;
    if recent != returning
        && !matches!(
            world.windows()[recent].placement(),
            WindowPlacement::Tiling { .. }
        )
    {
        return None;
    }
    let leaf = recent_leaf(world, workspace.root_tiling())?;
    let (parent, index) = world.nearest_alive_tiling_parent(leaf)?;
    Some((parent, index + 1))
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
    mac_replacements: Vec<WindowShowMoveOp>,
    gnome_shows: BTreeMap<PlatformWindowHandle, GnomeShowGuard>,
    held_transfers: Vec<PlatformWindowHandle>,
    carry_hides: Vec<(WindowHideOp, RecoveryEntry)>,
    retry_shows: Vec<(Option<SetFrameRequest>, WindowShowMoveOp)>,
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

#[cfg(test)]
mod runtime_gaps_tests {
    use super::*;
    use crate::wal::FaultWalWriter;
    use aero_config::{ParseOptions, parse_config_str};
    use aero_platform::{CoordSpace, mock::MockPlatformBackend};

    pub(super) fn test_monitor(id: &str, x: i32, width: i32) -> MonitorInfo {
        MonitorInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            is_primary: x == 0,
            rect: Rect::new(x, 0, width, 800),
            work_area: Rect::new(x, 0, width, 800),
            coord_space: CoordSpace::Logical,
            scale_factor: 1.0,
            tiling_height_inset: 0,
            appkit_screen_index: None,
        }
    }

    fn make_brain(
        toml: &str,
        monitors: Vec<MonitorInfo>,
        read_only: bool,
        config_path: Option<PathBuf>,
    ) -> DaemonBrain {
        let backend = Arc::new(MockPlatformBackend::new(
            BackendCapabilities::DYNAMIC_HOTKEY_RELOAD,
        ));
        make_brain_with_backend(toml, monitors, read_only, config_path, backend)
    }

    fn make_brain_with_backend(
        toml: &str,
        monitors: Vec<MonitorInfo>,
        read_only: bool,
        config_path: Option<PathBuf>,
        backend: Arc<dyn PlatformBackend>,
    ) -> DaemonBrain {
        let parsed = parse_config_str(
            toml,
            &ParseOptions {
                active_profile: TargetProfile::LinuxKde,
                ..ParseOptions::default()
            },
        );
        assert!(
            parsed.allow_reload_config(),
            "config failed: {:?}",
            parsed.errors
        );
        let coord = Arc::new(PlanCoordinator::new(
            backend.clone(),
            Arc::new(FaultWalWriter::new()),
            crate::PlanCoordinatorConfig::default(),
        ));
        let cfg = BrainConfig {
            profile: TargetProfile::LinuxKde,
            config: parsed.active_config().clone(),
            explicit_config_path: config_path.clone(),
            config_path,
            initial_config_hash: None,
            monitors,
            read_only,
            server_version_and_hash: "test".to_owned(),
            sync_plan_execution: true,
        };
        DaemonBrain::new(cfg, backend, coord, SubscriberHub::new(), SimInstant(0))
    }

    #[test]
    fn editor_activation_respects_lock_and_read_only_without_thawing() {
        let mut brain = make_brain(
            "config-version = 2",
            vec![test_monitor("one", 0, 1200)],
            false,
            None,
        );
        brain.profile = TargetProfile::Windows;
        let (editor, requests) = crate::desktop::Editor::capture();
        brain.settings_editor = Some(editor);
        let activate = |brain: &mut DaemonBrain, read_only| {
            let req = ClientRequest::new(
                vec!["internal-open-settings".into()],
                String::new(),
                None,
                None,
            );
            brain.submit_ipc_request(1, req, read_only, SimInstant(5));
            brain.take_completed_ipc()[0].answer.exit_code
        };
        assert_ne!(activate(&mut brain, true), 0);
        assert!(requests.try_recv().is_err());
        assert_eq!(activate(&mut brain, false), 0);
        assert!(requests.try_recv().is_ok());
        brain.handle_session_locked(SimInstant(5));
        for read_only in [false, true] {
            assert_ne!(activate(&mut brain, read_only), 0);
            assert!(brain.world.is_lock_frozen());
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn tray_open_app_rules_dispatches_snapshot_when_enabled_or_paused_and_blocks_read_only_or_locked()
     {
        let mut brain = make_brain("", vec![test_monitor("one", 0, 1200)], false, None);
        let (editor, requests) = crate::desktop::Editor::capture();
        brain.settings_editor = Some(editor);

        // Enabled: OpenAppRules emits snapshot with open_app_rules = true, focus_app = None.
        brain.push_platform_event(PlatformEvent::TrayAction {
            action: TrayAction::OpenAppRules,
            at: SimInstant(10),
        });
        brain.drain_all(SimInstant(10));
        let (snap, _) = requests
            .try_recv()
            .unwrap_or_else(|e| panic!("expected OpenAppRules snapshot while enabled: {e}"));
        assert!(snap.open_app_rules);
        assert!(snap.focus_app.is_none());

        // Paused (enabled = false): OpenAppRules still works, matching Settings….
        brain.enabled = false;
        brain.push_platform_event(PlatformEvent::TrayAction {
            action: TrayAction::OpenAppRules,
            at: SimInstant(20),
        });
        brain.drain_all(SimInstant(20));
        let (paused_snap, _) = requests
            .try_recv()
            .unwrap_or_else(|e| panic!("expected OpenAppRules snapshot while paused: {e}"));
        assert!(paused_snap.open_app_rules);
        assert!(paused_snap.focus_app.is_none());

        // Read-only daemon: blocked.
        brain.enabled = true;
        brain.read_only_daemon = true;
        brain.push_platform_event(PlatformEvent::TrayAction {
            action: TrayAction::OpenAppRules,
            at: SimInstant(30),
        });
        brain.drain_all(SimInstant(30));
        assert!(requests.try_recv().is_err());

        // Session locked: blocked.
        brain.read_only_daemon = false;
        brain.handle_session_locked(SimInstant(40));
        brain.push_platform_event(PlatformEvent::TrayAction {
            action: TrayAction::OpenAppRules,
            at: SimInstant(40),
        });
        brain.drain_all(SimInstant(40));
        assert!(requests.try_recv().is_err());
    }

    fn run_shell_exit(brain: &mut DaemonBrain, line: &str) -> i32 {
        let aero_cli_args::ParsedCmd::Cmd(shell) =
            aero_cli_args::parse_shell_commands(line, false, false)
        else {
            panic!("failed to parse '{line}'");
        };
        let aero_cli_args::Shell::Cmd(cmd) = shell.clone() else {
            panic!("expected single cmd for '{line}'");
        };
        let tx = ActiveTransaction::new(QueuedTransaction {
            hotkey_at: None,
            hotkey_epoch: None,
            anchor_window: None,
            anchor_workspace: None,
            origin: TransactionOrigin::Ipc {
                request_id: 1,
                stdin: String::new(),
                read_only: brain.read_only_daemon,
            },
            shell,
        });
        match brain.execute_single_cmd(&cmd, &tx) {
            CmdStepOutcome::Finished { exit_code, .. } => exit_code,
            other => panic!("unexpected outcome for '{line}': {other:?}"),
        }
    }

    #[test]
    fn gaps_exact_replay_handles_floor_ceiling_and_uniform_to_heterogeneous_hotplug() {
        // 1. Floor-clamp divergence: [2, 10] -5 -> [0, 5], +5 -> [5, 10] survives hotplug.
        let toml_floor = r"
config-version = 2
[gaps.inner]
horizontal = [{ monitor.'m1' = 2 }, 10]
vertical = 0
";
        let m1 = test_monitor("m1", 0, 1000);
        let m2 = test_monitor("m2", 1000, 1000);
        let mut brain = make_brain(toml_floor, vec![m1.clone(), m2.clone()], false, None);
        assert_eq!(run_shell_exit(&mut brain, "gaps inner-horizontal -5"), 0);
        assert_eq!(brain.world.settings.monitor_gaps[0].inner_horizontal, 0);
        assert_eq!(brain.world.settings.monitor_gaps[1].inner_horizontal, 5);
        assert_eq!(run_shell_exit(&mut brain, "gaps inner-horizontal +5"), 0);
        assert_eq!(brain.world.settings.monitor_gaps[0].inner_horizontal, 5);
        assert_eq!(brain.world.settings.monitor_gaps[1].inner_horizontal, 10);
        brain.handle_monitor_topology_changed(2, vec![m1.clone(), m2.clone()]);
        assert_eq!(brain.world.settings.monitor_gaps[0].inner_horizontal, 5);
        assert_eq!(brain.world.settings.monitor_gaps[1].inner_horizontal, 10);

        // 2. Ceiling-clamp divergence: [254, 10] +5 -> [256, 15], -10 -> [246, 5] survives hotplug.
        let toml_ceil = r"
config-version = 2
[gaps.inner]
horizontal = [{ monitor.'m1' = 254 }, 10]
vertical = 0
";
        let mut brain = make_brain(toml_ceil, vec![m1.clone(), m2.clone()], false, None);
        assert_eq!(run_shell_exit(&mut brain, "gaps inner-horizontal +5"), 0);
        assert_eq!(brain.world.settings.monitor_gaps[0].inner_horizontal, 256);
        assert_eq!(brain.world.settings.monitor_gaps[1].inner_horizontal, 15);
        assert_eq!(run_shell_exit(&mut brain, "gaps inner-horizontal -10"), 0);
        assert_eq!(brain.world.settings.monitor_gaps[0].inner_horizontal, 246);
        assert_eq!(brain.world.settings.monitor_gaps[1].inner_horizontal, 5);
        brain.handle_monitor_topology_changed(2, vec![m1.clone(), m2.clone()]);
        assert_eq!(brain.world.settings.monitor_gaps[0].inner_horizontal, 246);
        assert_eq!(brain.world.settings.monitor_gaps[1].inner_horizontal, 5);

        // 3. Uniform-to-heterogeneous hotplug: [5] +5 -> [10], plug m2 (20) -> [10, 25].
        let toml_hotplug = r"
config-version = 2
[gaps.inner]
horizontal = [{ monitor.'m2' = 20 }, 5]
vertical = 0
";
        let mut brain = make_brain(toml_hotplug, vec![m1.clone()], false, None);
        assert_eq!(run_shell_exit(&mut brain, "gaps inner-horizontal +5"), 0);
        assert_eq!(brain.world.settings.gaps.inner_horizontal, 10);
        brain.handle_monitor_topology_changed(2, vec![m1, m2]);
        assert_eq!(brain.world.settings.monitor_gaps[0].inner_horizontal, 10);
        assert_eq!(brain.world.settings.monitor_gaps[1].inner_horizontal, 25);

        // 4. TOML > 256: Sub(5) twice and Add(0) snap cleanly to 256 and replay identically.
        let toml_over = r"
config-version = 2
[gaps.inner]
horizontal = 300
vertical = 300
";
        let m1_over = test_monitor("m1", 0, 1200);
        let mut over = make_brain(toml_over, vec![m1_over.clone()], false, None);
        assert_eq!(run_shell_exit(&mut over, "gaps inner-horizontal -5"), 0);
        assert_eq!(over.world.settings.gaps.inner_horizontal, 251);
        assert_eq!(run_shell_exit(&mut over, "gaps inner-horizontal -5"), 0);
        assert_eq!(over.world.settings.gaps.inner_horizontal, 246);
        assert_eq!(run_shell_exit(&mut over, "gaps inner-vertical +0"), 0);
        assert_eq!(over.world.settings.gaps.inner_vertical, 256);
        over.handle_monitor_topology_changed(2, vec![m1_over]);
        assert_eq!(over.world.settings.gaps.inner_horizontal, 246);
        assert_eq!(over.world.settings.gaps.inner_vertical, 256);

        // 5. 1,000 alternating +5/-5 oscillations stay exact with O(1) state.
        let toml_osc = r"
config-version = 2
[gaps.inner]
horizontal = 10
vertical = 0
";
        let m1_osc = test_monitor("m1", 0, 1200);
        let mut osc = make_brain(toml_osc, vec![m1_osc.clone()], false, None);
        for _ in 0..500 {
            assert_eq!(run_shell_exit(&mut osc, "gaps inner-horizontal +5"), 0);
            assert_eq!(run_shell_exit(&mut osc, "gaps inner-horizontal -5"), 0);
        }
        assert_eq!(osc.world.settings.gaps.inner_horizontal, 10);
        osc.handle_monitor_topology_changed(2, vec![m1_osc.clone()]);
        assert_eq!(osc.world.settings.gaps.inner_horizontal, 10);

        // 6. `gaps all` + `gaps outer` preserve all 6 axes across hotplug.
        assert_eq!(run_shell_exit(&mut osc, "gaps all +5"), 0);
        assert_eq!(osc.world.settings.gaps.inner_horizontal, 15);
        assert_eq!(osc.world.settings.gaps.inner_vertical, 5);
        assert_eq!(osc.world.settings.gaps.outer_left, 5);
        assert_eq!(osc.world.settings.gaps.outer_right, 5);
        assert_eq!(osc.world.settings.gaps.outer_top, 5);
        assert_eq!(osc.world.settings.gaps.outer_bottom, 5);
        assert_eq!(run_shell_exit(&mut osc, "gaps outer +10"), 0);
        osc.handle_monitor_topology_changed(3, vec![m1_osc]);
        assert_eq!(osc.world.settings.gaps.inner_horizontal, 15);
        assert_eq!(osc.world.settings.gaps.inner_vertical, 5);
        assert_eq!(osc.world.settings.gaps.outer_left, 15);
        assert_eq!(osc.world.settings.gaps.outer_right, 15);
        assert_eq!(osc.world.settings.gaps.outer_top, 15);
        assert_eq!(osc.world.settings.gaps.outer_bottom, 15);
    }

    #[test]
    fn gaps_outer_and_all_fault_cases_replay_across_hotplug() {
        // Outer negative/over-256/`Add(0)`/`Set(u32::MAX)`/saturation divergence replay cleanly.
        let toml_outer = r"
config-version = 2
[gaps.inner]
horizontal = 0
vertical = 10
[gaps.outer]
left = -8
right = 300
top = 250
bottom = 10
";
        let m_out = test_monitor("m1", 0, 1200);
        let mut og = make_brain(toml_outer, vec![m_out.clone()], false, None);
        assert_eq!(run_shell_exit(&mut og, "gaps outer -5"), 0);
        assert_eq!(og.world.settings.gaps.outer_left, -8); // visual no-op on left
        assert_eq!(og.world.settings.gaps.outer_right, 251); // 300 snapped to 256 then -5
        assert_eq!(og.world.settings.gaps.outer_top, 245);
        assert_eq!(og.world.settings.gaps.outer_bottom, 5);
        assert_eq!(run_shell_exit(&mut og, "gaps outer +0"), 0);
        og.handle_monitor_topology_changed(2, vec![m_out.clone()]);
        assert_eq!(og.world.settings.gaps.outer_left, 0);
        assert_eq!(og.world.settings.gaps.outer_right, 251);
        assert_eq!(og.world.settings.gaps.outer_top, 245);
        assert_eq!(og.world.settings.gaps.outer_bottom, 5);
        assert_eq!(run_shell_exit(&mut og, "gaps all +20"), 0);
        og.handle_monitor_topology_changed(3, vec![m_out.clone()]);
        assert_eq!(og.world.settings.gaps.inner_horizontal, 20);
        assert_eq!(og.world.settings.gaps.inner_vertical, 30);
        assert_eq!(og.world.settings.gaps.outer_left, 20);
        assert_eq!(og.world.settings.gaps.outer_right, 256);
        assert_eq!(og.world.settings.gaps.outer_top, 256);
        assert_eq!(og.world.settings.gaps.outer_bottom, 25);
        assert_eq!(
            run_shell_exit(&mut og, &format!("gaps outer {}", u32::MAX)),
            0
        );
        og.handle_monitor_topology_changed(4, vec![m_out]);
        assert_eq!(
            og.world.settings.gaps.outer_left,
            aero_core::MAX_RUNTIME_GAP_PX
        );
        assert_eq!(
            og.world.settings.gaps.outer_right,
            aero_core::MAX_RUNTIME_GAP_PX
        );
        assert_eq!(
            og.world.settings.gaps.outer_top,
            aero_core::MAX_RUNTIME_GAP_PX
        );
        assert_eq!(
            og.world.settings.gaps.outer_bottom,
            aero_core::MAX_RUNTIME_GAP_PX
        );
    }

    fn seed_clamped_tile_pair(brain: &mut DaemonBrain) -> PlatformWindowHandle {
        let ws = brain.world.global_focus().workspace;
        let root = brain.world.workspaces()[ws].root_tiling();
        let (h1, h2) = (PlatformWindowHandle(1), PlatformWindowHandle(2));
        for h in [h1, h2] {
            let _ = brain.world.insert_window(
                aero_core::NewWindowSpec {
                    handle: h,
                    pid: 100,
                    process_start_time: 1,
                    app_id: "app".to_owned(),
                    app_name: "app".to_owned(),
                    title: "win".to_owned(),
                    initial_rect: Rect::new(0, 0, 500, 600),
                    detected_at: SimInstant(0),
                },
                WindowPlacement::Tiling { parent: root },
                false,
            );
        }
        let _ = brain
            .geometry_fsm
            .prepare_set_frame(crate::echo::SetFrameRequest {
                handle: h1,
                tx_gen: 1,
                req_rect: Rect::new(0, 0, 500, 600),
                prev_rect: None,
                cross_dpi: false,
                async_configure: false,
                tolerance: 2,
                now: SimInstant(0),
            });
        for t in 1..=2 {
            let _ = brain.geometry_fsm.on_apply_outcome(
                &ApplyOutcome::Clamped {
                    handle: h1,
                    tx_gen: 1,
                    observed_rect: Rect::new(0, 0, 600, 600),
                    min_size: aero_platform::Size::new(600, 600),
                },
                1,
                SimInstant(t),
            );
        }
        if let Some(wk1) = brain.world.window_by_handle(h1) {
            brain.world.set_window_manageability(
                wk1,
                Manageability::Clamped {
                    min_size: aero_platform::Size::new(600, 600),
                },
            );
        }
        brain
            .last_dispatched_rects
            .insert(h1, Rect::new(0, 0, 500, 600));
        brain.unobserved_moves.insert(PlatformWindowHandle(77));
        h1
    }

    #[test]
    fn gaps_enforces_read_only_disabled_noop_reload_reset_and_repeat_admission()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let cfg_path = dir.path().join("aerogrid.toml");
        let toml = r"
config-version = 2
[gaps.inner]
horizontal = 4
vertical = 4
[mode.main.binding]
ctrl-alt-shift-equal = 'gaps inner +5'
ctrl-alt-shift-minus = 'gaps inner 10'
ctrl-alt-shift-0 = 'gaps inner +0'
";
        std::fs::write(&cfg_path, toml)?;
        let m1 = test_monitor("m1", 0, 1200);

        // Read-only rejects gaps.
        let mut ro_brain = make_brain(toml, vec![m1.clone()], true, Some(cfg_path.clone()));
        assert_eq!(run_shell_exit(&mut ro_brain, "gaps inner +5"), 2);
        assert_eq!(ro_brain.world.settings.gaps.inner_horizontal, 4);

        // Normal brain: Set(u32::MAX) clamps to 256 and clears clamped state on affected tiles.
        let mut brain = make_brain(toml, vec![m1], false, Some(cfg_path));
        let h1 = seed_clamped_tile_pair(&mut brain);
        assert_eq!(
            run_shell_exit(&mut brain, &format!("gaps inner {}", u32::MAX)),
            0
        );
        assert_eq!(
            brain.world.settings.gaps.inner_horizontal,
            aero_core::MAX_RUNTIME_GAP_PX
        );
        assert!(matches!(
            brain.geometry_fsm.state(h1),
            Some(crate::echo::GeometryState::Idle { .. })
        ));
        assert!(brain.world.window_by_handle(h1).is_some_and(|wk| matches!(
            brain.world.windows()[wk].manageability,
            Manageability::Managed
        )));
        assert!(!brain.last_dispatched_rects.contains_key(&h1));
        assert!(!brain.unobserved_moves.contains(&PlatformWindowHandle(77)));

        brain.unobserved_moves.insert(PlatformWindowHandle(99));
        assert_eq!(run_shell_exit(&mut brain, "gaps inner +5"), 0);
        assert!(brain.unobserved_moves.contains(&PlatformWindowHandle(99)));

        // Disabled rejects gaps.
        brain.enabled = false;
        assert_eq!(run_shell_exit(&mut brain, "gaps inner -5"), 2);
        brain.enabled = true;

        // Reload-config resets runtime override back to TOML (4).
        assert_eq!(run_shell_exit(&mut brain, "reload-config --no-gui"), 0);
        assert_eq!(brain.world.settings.gaps.inner_horizontal, 4);
        assert!(brain.runtime_gaps.is_empty());

        // Repeat admission: only 'gaps inner +5' repeats; 'gaps inner +0' and 'gaps inner 10' drop.
        let (id_zero, id_minus, id_equal) = {
            let mode_cfg = &brain.config.modes["main"];
            let find = |raw_name: &str| -> Result<u32, Box<dyn std::error::Error>> {
                let Some((i, _)) = mode_cfg
                    .bindings
                    .values()
                    .enumerate()
                    .find(|(_, b)| b.description_with_key_notation.contains(raw_name))
                else {
                    return Err(format!("missing binding '{raw_name}'").into());
                };
                Ok(u32::try_from(i + 1)?)
            };
            (find("0")?, find("minus")?, find("equal")?)
        };
        brain.lane2_tx_queue.clear();
        brain.enqueue_hotkey_binding(id_zero, true, SimInstant(1));
        assert!(brain.lane2_tx_queue.is_empty());
        brain.enqueue_hotkey_binding(id_minus, true, SimInstant(2));
        assert!(brain.lane2_tx_queue.is_empty());
        brain.enqueue_hotkey_binding(id_equal, true, SimInstant(3));
        assert_eq!(brain.lane2_tx_queue.len(), 1);
        Ok(())
    }

    #[test]
    fn new_window_opens_on_frame_monitor_and_reload_to_auto_syncs_empty_portrait_ws()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let cfg_path = dir.path().join("aerogrid.toml");
        let horiz_toml = "config-version = 2\ndefault-root-container-orientation = 'horizontal'\npersistent-workspaces = ['1', '2']\n";
        std::fs::write(&cfg_path, horiz_toml)?;

        let mut dp2 = test_monitor("DP-2", 0, 1440);
        dp2.is_primary = false;
        dp2.rect = Rect::new(0, 0, 1440, 2560);
        dp2.work_area = Rect::new(0, 0, 1440, 2560);
        let mut dp3 = test_monitor("DP-3", 1440, 3440);
        dp3.rect = Rect::new(1440, 0, 3440, 1440);
        dp3.work_area = Rect::new(1440, 0, 3440, 1440);
        dp3.is_primary = true;

        let mut brain = make_brain(horiz_toml, vec![dp2, dp3], false, Some(cfg_path.clone()));
        let (mk2, mk3) = (
            brain.world.monitor_order()[0],
            brain.world.monitor_order()[1],
        );
        let ws2 = brain.world.monitors()[mk2].visible_workspace();
        let ws3 = brain.world.monitors()[mk3].visible_workspace();
        assert_eq!(brain.world.global_focus().workspace, ws3);

        // Reloading config to 'auto' flips empty ws2 on portrait DP-2 to Vertical.
        let auto_toml = "config-version = 2\ndefault-root-container-orientation = 'auto'\npersistent-workspaces = ['1', '2']\n";
        std::fs::write(&cfg_path, auto_toml)?;
        assert_eq!(run_shell_exit(&mut brain, "reload-config --no-gui"), 0);
        assert_eq!(
            brain.world.containers()[brain.world.workspaces()[ws2].root_tiling()].orientation,
            aero_core::Orientation::Vertical
        );
        assert_eq!(
            brain.world.containers()[brain.world.workspaces()[ws3].root_tiling()].orientation,
            aero_core::Orientation::Horizontal
        );
        // auto -> auto reload preserves an explicit override on empty ws2.
        assert_eq!(
            brain
                .world
                .cmd_layout_on(ws2, None, true, &[aero_core::LayoutToggleTarget::HTiles]),
            Ok(true)
        );
        assert_eq!(run_shell_exit(&mut brain, "reload-config --no-gui"), 0);
        assert_eq!(
            brain.world.containers()[brain.world.workspaces()[ws2].root_tiling()].orientation,
            aero_core::Orientation::Horizontal
        );

        // Simulate launching a window whose initial frame lands on DP-2 while focus is on DP-3.
        let h_browser = PlatformWindowHandle(901);
        brain.handle_window_created(
            WindowCreationInfo {
                handle: h_browser,
                pid: 901,
                process_start_time: 1,
                app_id: "browser".to_owned(),
                app_name: "Browser".to_owned(),
                title: "Browser".to_owned(),
                frame: Rect::new(100, 100, 900, 700),
                is_rule_float: false,
                is_floating_default: false,
                is_native_fullscreen: false,
                is_minimized: false,
                is_app_hidden: false,
                is_xwayland: false,
            },
            SimInstant(10),
        );
        let wk_browser = brain
            .world
            .window_by_handle(h_browser)
            .ok_or("browser not inserted")?;
        assert_eq!(brain.world.window_workspace(wk_browser), Some(ws2));
        // Focus stays on DP-3 until the compositor reports WindowFocused for the new window.
        assert_eq!(brain.world.global_focus().workspace, ws3);
        Ok(())
    }

    #[test]
    fn background_config_reload_allows_manual_when_paused_and_rejects_watcher() {
        let mut brain = make_brain(
            "config-version = 2\n",
            vec![test_monitor("one", 0, 1200)],
            false,
            None,
        );
        brain.enabled = false;
        let toml = "config-version = 2\n[gaps]\ninner.horizontal = 12\n".to_owned();
        let hash = *blake3::hash(toml.as_bytes()).as_bytes();
        let loaded = LoadedConfigSource {
            raw_toml: toml,
            active_path: None,
            content_hash: hash,
            merge_defaults: false,
        };

        let watcher_res = brain.apply_background_config_reload(loaded.clone(), false);
        assert_ne!(
            watcher_res.exit_code, 0,
            "watcher reload must be rejected while paused"
        );
        assert_ne!(brain.last_loaded_config_hash, Some(hash));

        let manual_res = brain.apply_background_config_reload(loaded.clone(), true);
        assert_eq!(
            manual_res.exit_code, 0,
            "manual settings reload must succeed while paused: {manual_res:?}"
        );
        assert_eq!(brain.last_loaded_config_hash, Some(hash));

        // Read-only and shutdown states must still reject manual reloads.
        brain.read_only_daemon = true;
        assert_ne!(
            brain
                .apply_background_config_reload(loaded.clone(), true)
                .exit_code,
            0
        );
        brain.read_only_daemon = false;
        brain.shutdown_requested = true;
        assert_ne!(
            brain.apply_background_config_reload(loaded, true).exit_code,
            0
        );
    }

    struct RecordingSettingsBackend {
        inner: MockPlatformBackend,
        activations: std::sync::Mutex<Vec<(u32, Option<PlatformWindowHandle>)>>,
    }

    impl PlatformBackend for RecordingSettingsBackend {
        fn capabilities(&self) -> BackendCapabilities {
            self.inner.capabilities()
        }
        fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<WindowShowMoveOp>) {
            self.inner.dispatch_show_and_move(plan_id, ops);
        }
        fn dispatch_hide_and_focus(
            &self,
            plan_id: u64,
            hides: Vec<WindowHideOp>,
            focus: Option<FocusOp>,
        ) {
            self.inner.dispatch_hide_and_focus(plan_id, hides, focus);
        }
        fn dispatch_warp_pointer(&self, plan_id: u64, point: Point) {
            self.inner.dispatch_warp_pointer(plan_id, point);
        }
        fn set_active_bindings_async(
            &self,
            token: CommandToken,
            mode: &str,
            keymap: Arc<aero_platform::CompiledKeymap>,
        ) {
            self.inner.set_active_bindings_async(token, mode, keymap);
        }
        fn request_full_refresh(&self, epoch: u64) {
            self.inner.request_full_refresh(epoch);
        }
        fn close_window_async(
            &self,
            token: CommandToken,
            handle: PlatformWindowHandle,
            quit_if_last: bool,
        ) {
            self.inner.close_window_async(token, handle, quit_if_last);
        }
        fn fetch_window_titles_async(
            &self,
            token: CommandToken,
            handles: Vec<PlatformWindowHandle>,
        ) {
            self.inner.fetch_window_titles_async(token, handles);
        }
        fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle) {
            self.inner.dump_window_debug_info_async(token, handle);
        }
        fn query_pointer_position_async(&self, token: CommandToken) {
            self.inner.query_pointer_position_async(token);
        }
        fn adjust_volume_async(&self, token: CommandToken, op: aero_platform::backend::VolumeOp) {
            self.inner.adjust_volume_async(token, op);
        }
        fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
            self.inner.set_login_item_async(token, enabled);
        }
        fn set_native_window_state_async(
            &self,
            token: CommandToken,
            handle: PlatformWindowHandle,
            op: NativeWindowStateOp,
        ) {
            self.inner.set_native_window_state_async(token, handle, op);
        }
        fn activate_settings_window(&self, pid: u32, handle: Option<PlatformWindowHandle>) {
            if let Ok(mut guard) = self.activations.lock() {
                guard.push((pid, handle));
            }
        }
        fn restore_all_windows_blocking(
            &self,
            entries: &[RecoveryEntry],
            timeout: std::time::Duration,
        ) -> RestoreSummary {
            self.inner.restore_all_windows_blocking(entries, timeout)
        }
    }

    fn settings_info(handle: PlatformWindowHandle) -> WindowCreationInfo {
        WindowCreationInfo {
            handle,
            pid: 4242,
            process_start_time: 1,
            app_id: "org.aerogrid.Settings".to_owned(),
            app_name: "AeroGrid Settings".to_owned(),
            title: "AeroGrid Settings".to_owned(),
            frame: Rect::new(50, 50, 955, 706),
            is_rule_float: false,
            is_floating_default: false,
            is_native_fullscreen: false,
            is_minimized: false,
            is_app_hidden: false,
            is_xwayland: false,
        }
    }

    #[test]
    fn settings_window_activation_tracks_handle_and_skips_noninteractive_replay() {
        let backend = Arc::new(RecordingSettingsBackend {
            inner: MockPlatformBackend::new(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD),
            activations: std::sync::Mutex::new(Vec::new()),
        });
        let mut brain = make_brain_with_backend(
            "config-version = 2\n",
            vec![test_monitor("one", 0, 1200)],
            false,
            None,
            backend.clone(),
        );
        let (editor, _requests) = crate::desktop::Editor::capture();
        let pid_slot = editor.pid_slot();
        brain.settings_editor = Some(editor);

        let take_calls = || -> Vec<(u32, Option<PlatformWindowHandle>)> {
            backend
                .activations
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default()
        };

        // pid == 0: tray action and IPC activation must NOT call activate_settings_window.
        brain.push_platform_event(PlatformEvent::TrayAction {
            action: TrayAction::EditConfig,
            at: SimInstant(1),
        });
        brain.drain_all(SimInstant(1));
        let req = ClientRequest::new(
            vec!["internal-open-settings".into()],
            String::new(),
            None,
            None,
        );
        brain.submit_ipc_request(1, req, false, SimInstant(2));
        assert!(
            take_calls().is_empty(),
            "must not activate settings window when editor pid == 0"
        );

        // Non-interactive WindowDiscovered records the handle but does NOT activate.
        pid_slot.store(4242, Ordering::Release);
        let h1 = PlatformWindowHandle(9001);
        brain.push_platform_event(PlatformEvent::WindowDiscovered {
            info: Box::new(settings_info(h1)),
            at: SimInstant(3),
        });
        brain.drain_all(SimInstant(3));
        assert_eq!(brain.settings_window_handle, Some(h1));
        assert!(
            take_calls().is_empty(),
            "non-interactive WindowDiscovered must not activate settings window"
        );

        // Interactive WindowCreated activates with (pid, Some(handle)).
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: settings_info(h1),
            at: SimInstant(4),
        });
        brain.drain_all(SimInstant(4));
        assert_eq!(take_calls(), vec![(4242, Some(h1))]);

        // Tray action and IPC activation pass (pid, settings_window_handle).
        brain.push_platform_event(PlatformEvent::TrayAction {
            action: TrayAction::EditConfig,
            at: SimInstant(5),
        });
        brain.drain_all(SimInstant(5));
        assert_eq!(take_calls(), vec![(4242, Some(h1))]);

        let req2 = ClientRequest::new(
            vec!["internal-open-settings".into()],
            String::new(),
            None,
            None,
        );
        brain.submit_ipc_request(2, req2, false, SimInstant(6));
        assert_eq!(take_calls(), vec![(4242, Some(h1))]);

        // WindowDestroyed clears settings_window_handle.
        brain.push_platform_event(PlatformEvent::WindowDestroyed {
            handle: h1,
            at: SimInstant(7),
        });
        brain.drain_all(SimInstant(7));
        assert_eq!(brain.settings_window_handle, None);

        // KWinFullRefresh without the handle clears settings_window_handle and does not activate.
        let h2 = PlatformWindowHandle(9002);
        brain.push_platform_event(PlatformEvent::WindowCreated {
            info: settings_info(h2),
            at: SimInstant(8),
        });
        brain.drain_all(SimInstant(8));
        assert_eq!(brain.settings_window_handle, Some(h2));
        let _ = take_calls();
        brain.push_platform_event(PlatformEvent::KWinFullRefresh {
            monitors: vec![test_monitor("one", 0, 1200)],
            live_windows: Vec::new(),
            minimize_ownership_known: true,
            at: SimInstant(9),
        });
        brain.drain_all(SimInstant(9));
        assert_eq!(brain.settings_window_handle, None);
        assert_eq!(take_calls(), []);
    }
}
