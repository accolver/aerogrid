//! Async Tokio runtime wrapper connecting [`DaemonBrain`] + [`PlanCoordinator`] to
//! [`IpcServer`] (`IpcServiceHandler`), plus [`HeadlessMockBackend`] for `--mock-backend`
//! live UDS daemon smoke and E2E testing (`TDD.md §6.2`).

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aero_cli_args::{CmdArgs, ParsedCmd, ServerEventType, parse_cmd_args};
use aero_ipc::server::IpcServiceHandler;
use aero_ipc::subscribe::SubscriberHub;
use aero_ipc::{ClientRequest, ServerAnswer, ServerEvent};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, PlatformBackend,
    PlatformEvent, PlatformWindowHandle, Point, RecoveryEntry, Rect, RestoreSummary, RpcPayload,
    SimInstant, VolumeOp, WindowHideOp, WindowShowMoveOp,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::brain::{BrainConfig, DaemonBrain, DispatchedPlanPacket};
use crate::coordinator::PlanCoordinator;

/// Bounded capacity for internal Brain actor command/event channel (`AGENTS.md §5.2`).
const ACTOR_INBOX_CAPACITY: usize = 1024;
/// Periodic deadline sweep tick (`50 ms`) when the daemon is active.
const DEADLINE_SWEEP_INTERVAL: Duration = Duration::from_millis(50);

enum ActorMsg {
    PlatformEvent(PlatformEvent),
    IpcRequest {
        request_id: u64,
        request: ClientRequest,
        read_only: bool,
        reply: oneshot::Sender<ServerAnswer>,
    },
    PreloadedReloadConfig {
        raw: String,
        dry_run: bool,
        warnings_as_errors: bool,
        read_only: bool,
        reply: Option<oneshot::Sender<ServerAnswer>>,
    },
    InitialSubscribe {
        events: Vec<ServerEventType>,
        reply: oneshot::Sender<Vec<ServerEvent>>,
    },
}

/// Handle to a running Tokio-hosted [`DaemonBrain`] actor implementing [`IpcServiceHandler`].
#[derive(Clone)]
pub struct DaemonHandle {
    tx: mpsc::Sender<ActorMsg>,
    next_request_id: Arc<AtomicU64>,
    hub: Arc<SubscriberHub>,
    config_path: Option<PathBuf>,
    shutdown_tx: watch::Sender<bool>,
}

impl std::fmt::Debug for DaemonHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonHandle").finish_non_exhaustive()
    }
}

impl DaemonHandle {
    /// Spawns the Brain actor loop on the current Tokio runtime and returns a cloneable handle.
    #[must_use]
    pub fn spawn(
        cfg: BrainConfig,
        backend: Arc<dyn PlatformBackend>,
        coordinator: Arc<PlanCoordinator>,
        hub: Arc<SubscriberHub>,
    ) -> Self {
        Self::spawn_with_clock_origin(cfg, backend, coordinator, hub, Instant::now())
    }

    /// Spawns the Brain actor loop sharing a caller-provided monotonic `Instant` clock origin
    /// with the OS worker thread so `SimInstant` timestamps stay strictly synchronized (`L6`).
    #[must_use]
    pub fn spawn_with_clock_origin(
        mut cfg: BrainConfig,
        backend: Arc<dyn PlatformBackend>,
        coordinator: Arc<PlanCoordinator>,
        hub: Arc<SubscriberHub>,
        started_at: Instant,
    ) -> Self {
        cfg.sync_plan_execution = false;
        let config_path = cfg.config_path.clone();
        let (tx, rx) = mpsc::channel(ACTOR_INBOX_CAPACITY);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let brain = DaemonBrain::new(
            cfg,
            backend,
            Arc::clone(&coordinator),
            Arc::clone(&hub),
            SimInstant(0),
        );
        let tx_for_plans = tx.clone();
        tokio::spawn(run_actor_loop(
            brain,
            coordinator,
            rx,
            tx_for_plans,
            shutdown_rx,
            started_at,
        ));

        Self {
            tx,
            next_request_id: Arc::new(AtomicU64::new(1)),
            hub,
            config_path,
            shutdown_tx,
        }
    }

    #[must_use]
    pub fn subscriber_hub(&self) -> Arc<SubscriberHub> {
        Arc::clone(&self.hub)
    }

    /// Injects a [`PlatformEvent`] into the running Brain actor (non-blocking bounded send).
    pub async fn send_platform_event(&self, event: PlatformEvent) {
        let _ = self.tx.send(ActorMsg::PlatformEvent(event)).await;
    }

    /// Best-effort non-blocking try-send for synchronous backend callbacks.
    pub fn try_send_platform_event(&self, event: PlatformEvent) {
        let _ = self.tx.try_send(ActorMsg::PlatformEvent(event));
    }

    /// Sends a [`PlatformEvent`] from a dedicated non-Tokio OS worker thread (e.g. `aero-x11-worker`).
    ///
    /// Uses `blocking_send` for causal events so lifecycle/focus/apply/shutdown events are NEVER
    /// silently dropped under burst load, while high-rate coalescable pointer/geometry noise uses
    /// non-blocking `try_send` (`H5`).
    pub fn send_platform_event_from_os_thread(&self, event: PlatformEvent) {
        match event {
            PlatformEvent::PointerMoved { .. } | PlatformEvent::WindowGeometryObserved { .. } => {
                let _ = self.tx.try_send(ActorMsg::PlatformEvent(event));
            }
            causal => {
                let _ = self.tx.blocking_send(ActorMsg::PlatformEvent(causal));
            }
        }
    }

    /// Triggers a debounced config reload, reading disk off-Brain via `spawn_blocking` (`TDD.md §6.2.2`).
    pub fn try_trigger_config_reload(&self) {
        let Some(path) = self.config_path.clone() else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let Ok(Ok(raw)) =
                tokio::task::spawn_blocking(move || std::fs::read_to_string(&path)).await
            else {
                return;
            };
            let _ = tx
                .send(ActorMsg::PreloadedReloadConfig {
                    raw,
                    dry_run: false,
                    warnings_as_errors: false,
                    read_only: false,
                    reply: None,
                })
                .await;
        });
    }

    /// Requests graceful actor shutdown (invoking `ShutdownRequested` restore path).
    pub fn request_shutdown(&self) {
        let _ = self
            .tx
            .try_send(ActorMsg::PlatformEvent(PlatformEvent::ShutdownRequested));
        let _ = self.shutdown_tx.send(true);
    }

    /// Subscribes to daemon shutdown notifications (e.g., `SIGTERM`, `SelectionClear`).
    #[must_use]
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }
}

impl IpcServiceHandler for DaemonHandle {
    fn handle_rpc<'a>(
        &'a self,
        request: ClientRequest,
        _negotiated_version: u32,
        read_only: bool,
    ) -> Pin<Box<dyn Future<Output = ServerAnswer> + Send + 'a>> {
        Box::pin(async move {
            // Offload `reload-config` disk I/O off the Brain actor (`TDD.md §6.2.2`).
            if let (
                Some(path),
                ParsedCmd::Cmd(CmdArgs::ReloadConfig {
                    dry_run,
                    warnings_as_errors,
                    ..
                }),
            ) = (self.config_path.clone(), parse_cmd_args(&request.args))
            {
                if read_only {
                    return ServerAnswer::fail(
                        "Command 'reload-config' is forbidden in --read-only mode",
                        env!("CARGO_PKG_VERSION"),
                    );
                }
                let raw = match tokio::task::spawn_blocking({
                    let p = path.clone();
                    move || std::fs::read_to_string(&p)
                })
                .await
                {
                    Ok(Ok(content)) => content,
                    Ok(Err(err)) => {
                        return ServerAnswer::fail(
                            format!("Failed to read config file '{}': {err}", path.display()),
                            env!("CARGO_PKG_VERSION"),
                        );
                    }
                    Err(err) => {
                        return ServerAnswer::fail(
                            format!("Config reader task failed: {err}"),
                            env!("CARGO_PKG_VERSION"),
                        );
                    }
                };
                let (reply_tx, reply_rx) = oneshot::channel();
                if self
                    .tx
                    .send(ActorMsg::PreloadedReloadConfig {
                        raw,
                        dry_run,
                        warnings_as_errors,
                        read_only,
                        reply: Some(reply_tx),
                    })
                    .await
                    .is_err()
                {
                    return ServerAnswer::fail(
                        "Daemon actor is unavailable",
                        env!("CARGO_PKG_VERSION"),
                    );
                }
                return reply_rx.await.unwrap_or_else(|_| {
                    ServerAnswer::fail(
                        "Daemon actor dropped reply channel",
                        env!("CARGO_PKG_VERSION"),
                    )
                });
            }

            let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
            let (reply_tx, reply_rx) = oneshot::channel();
            if self
                .tx
                .send(ActorMsg::IpcRequest {
                    request_id,
                    request,
                    read_only,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                return ServerAnswer::fail(
                    "Daemon actor is unavailable",
                    env!("CARGO_PKG_VERSION"),
                );
            }
            match reply_rx.await {
                Ok(answer) => answer,
                Err(_) => ServerAnswer::fail(
                    "Daemon actor dropped reply channel",
                    env!("CARGO_PKG_VERSION"),
                ),
            }
        })
    }

    fn initial_subscribe_events<'a>(
        &'a self,
        events: &'a [ServerEventType],
    ) -> Pin<Box<dyn Future<Output = Vec<ServerEvent>> + Send + 'a>> {
        let owned_events = events.to_vec();
        Box::pin(async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            if self
                .tx
                .send(ActorMsg::InitialSubscribe {
                    events: owned_events,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                return Vec::new();
            }
            reply_rx.await.unwrap_or_default()
        })
    }
}

async fn run_actor_loop(
    mut brain: DaemonBrain,
    coordinator: Arc<PlanCoordinator>,
    mut rx: mpsc::Receiver<ActorMsg>,
    plan_feedback_tx: mpsc::Sender<ActorMsg>,
    mut shutdown_rx: watch::Receiver<bool>,
    started: Instant,
) {
    let mut pending_replies: BTreeMap<u64, oneshot::Sender<ServerAnswer>> = BTreeMap::new();
    let mut sweep = tokio::time::interval(DEADLINE_SWEEP_INTERVAL);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe_msg = rx.recv() => {
                let Some(msg) = maybe_msg else {
                    break;
                };
                let now = sim_now(started);
                match msg {
                    ActorMsg::PlatformEvent(ev) => {
                        let is_shutdown = matches!(ev, PlatformEvent::ShutdownRequested);
                        brain.push_platform_event(ev);
                        brain.drain_all(now);
                        flush_outputs(&mut brain, &mut pending_replies, &coordinator, &plan_feedback_tx, started);
                        if is_shutdown {
                            break;
                        }
                    }
                    ActorMsg::IpcRequest { request_id, request, read_only, reply } => {
                        pending_replies.insert(request_id, reply);
                        brain.submit_ipc_request(request_id, request, read_only, now);
                        brain.drain_all(now);
                        flush_outputs(&mut brain, &mut pending_replies, &coordinator, &plan_feedback_tx, started);
                    }
                    ActorMsg::PreloadedReloadConfig {
                        raw,
                        dry_run,
                        warnings_as_errors,
                        read_only,
                        reply,
                    } => {
                        let answer = if read_only {
                            ServerAnswer::fail(
                                "Command 'reload-config' is forbidden in --read-only mode",
                                env!("CARGO_PKG_VERSION"),
                            )
                        } else {
                            brain.apply_preloaded_config_reload(&raw, dry_run, warnings_as_errors)
                        };
                        flush_outputs(&mut brain, &mut pending_replies, &coordinator, &plan_feedback_tx, started);
                        if let Some(tx_reply) = reply {
                            let _ = tx_reply.send(answer);
                        }
                    }
                    ActorMsg::InitialSubscribe { events, reply } => {
                        let initial = brain.initial_subscribe_events(&events);
                        let _ = reply.send(initial);
                    }
                }
            }
            _ = sweep.tick() => {
                if brain.has_pending_deadlines() {
                    let now = sim_now(started);
                    brain.expire_deadlines(now);
                    flush_outputs(&mut brain, &mut pending_replies, &coordinator, &plan_feedback_tx, started);
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let now = sim_now(started);
                    brain.push_platform_event(PlatformEvent::ShutdownRequested);
                    brain.drain_all(now);
                    flush_outputs(&mut brain, &mut pending_replies, &coordinator, &plan_feedback_tx, started);
                    break;
                }
            }
        }
    }
}

fn flush_outputs(
    brain: &mut DaemonBrain,
    pending_replies: &mut BTreeMap<u64, oneshot::Sender<ServerAnswer>>,
    coordinator: &Arc<PlanCoordinator>,
    plan_feedback_tx: &mpsc::Sender<ActorMsg>,
    started: Instant,
) {
    for completed in brain.take_completed_ipc() {
        if let Some(tx) = pending_replies.remove(&completed.request_id) {
            let _ = tx.send(completed.answer);
        }
    }
    for packet in brain.take_pending_async_plans() {
        spawn_plan_execution(
            Arc::clone(coordinator),
            packet,
            plan_feedback_tx.clone(),
            started,
        );
    }
}

fn spawn_plan_execution(
    coordinator: Arc<PlanCoordinator>,
    packet: DispatchedPlanPacket,
    feedback_tx: mpsc::Sender<ActorMsg>,
    started: Instant,
) {
    tokio::spawn(async move {
        let outcomes = coordinator
            .execute_plan_async(packet.plan, packet.monitors, packet.now_ms)
            .await;
        for outcome in outcomes {
            let _ = feedback_tx
                .send(ActorMsg::PlatformEvent(PlatformEvent::ApplyOutcome {
                    outcome,
                    at: sim_now(started),
                }))
                .await;
        }
    });
}

fn sim_now(started: Instant) -> SimInstant {
    let us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    SimInstant(us)
}

/// Self-acknowledging headless [`PlatformBackend`] used by `aerospaced --mock-backend` so real
/// CLI commands over Unix domain sockets (including `mode`, `close`, `volume`, `debug-windows`,
/// `move-mouse`) complete end-to-end without OS GUI APIs.
#[derive(Debug)]
pub struct HeadlessMockBackend {
    capabilities: BackendCapabilities,
    feedback: Mutex<Option<DaemonHandle>>,
    state: Mutex<HeadlessState>,
}

#[derive(Debug, Default)]
struct HeadlessState {
    rects: BTreeMap<PlatformWindowHandle, Rect>,
    hidden: BTreeMap<PlatformWindowHandle, bool>,
    focused: Option<PlatformWindowHandle>,
    pointer: Point,
}

impl HeadlessMockBackend {
    #[must_use]
    pub fn new(capabilities: BackendCapabilities) -> Self {
        Self {
            capabilities,
            feedback: Mutex::new(None),
            state: Mutex::new(HeadlessState::default()),
        }
    }

    /// Attaches the spawned [`DaemonHandle`] so async RPCs feed real `RpcResult`/`ApplyOutcome`
    /// events back into Lane 1.
    pub fn attach_handle(&self, handle: DaemonHandle) {
        if let Ok(mut guard) = self.feedback.lock() {
            *guard = Some(handle);
        }
    }

    fn emit(&self, event: PlatformEvent) {
        if let Ok(guard) = self.feedback.lock() {
            if let Some(handle) = guard.as_ref() {
                handle.try_send_platform_event(event);
            }
        }
    }
}

impl PlatformBackend for HeadlessMockBackend {
    fn capabilities(&self) -> BackendCapabilities {
        self.capabilities
    }

    fn dispatch_show_and_move(&self, _plan_id: u64, ops: Vec<WindowShowMoveOp>) {
        if let Ok(mut guard) = self.state.lock() {
            for op in &ops {
                if op.unhide {
                    guard.hidden.insert(op.handle, false);
                }
                guard.rects.insert(op.handle, op.target_rect);
            }
        }
        for op in ops {
            self.emit(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Applied {
                    handle: op.handle,
                    tx_gen: op.tx_gen,
                    observed_rect: op.target_rect,
                },
                at: SimInstant(0),
            });
        }
    }

    fn dispatch_hide_and_focus(
        &self,
        _plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    ) {
        if let Ok(mut guard) = self.state.lock() {
            for hide in &hides {
                guard.hidden.insert(hide.handle, true);
            }
            if let Some(f) = focus {
                guard.focused = f.target;
            }
        }
        for hide in hides {
            self.emit(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Hidden {
                    handle: hide.handle,
                    tx_gen: hide.tx_gen,
                },
                at: SimInstant(0),
            });
        }
        if let Some(f) = focus {
            self.emit(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied {
                    focus_gen: f.focus_gen,
                    target: f.target,
                },
                at: SimInstant(0),
            });
        }
    }

    fn dispatch_warp_pointer(&self, _plan_id: u64, point: Point) {
        if let Ok(mut guard) = self.state.lock() {
            guard.pointer = point;
        }
    }

    fn set_active_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        _keymap: Arc<CompiledKeymap>,
    ) {
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::BindingsApplied {
                mode: mode.to_owned(),
                warnings: Vec::new(),
            }),
            at: SimInstant(0),
        });
    }

    fn request_full_refresh(&self, epoch: u64) {
        self.emit(PlatformEvent::FullRefreshRequested { epoch });
    }

    fn close_window_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        _quit_if_last: bool,
    ) {
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::CloseDispatched { closed: true }),
            at: SimInstant(0),
        });
        self.emit(PlatformEvent::WindowDestroyed {
            handle,
            at: SimInstant(0),
        });
    }

    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>) {
        let entries = handles.into_iter().map(|h| (h, None)).collect();
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::WindowTitles(entries)),
            at: SimInstant(0),
        });
    }

    fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle) {
        let rect = self
            .state
            .lock()
            .ok()
            .and_then(|g| g.rects.get(&handle).copied());
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::WindowDebugInfo(format!(
                "handle: {}, observed_rect: {:?}",
                handle.0, rect
            ))),
            at: SimInstant(0),
        });
    }

    fn query_pointer_position_async(&self, token: CommandToken) {
        let pt = self.state.lock().map(|g| g.pointer).unwrap_or_default();
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::PointerPosition(pt)),
            at: SimInstant(0),
        });
    }

    fn adjust_volume_async(&self, token: CommandToken, _op: VolumeOp) {
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::VolumeAdjusted {
                percent: Some(50),
                muted: Some(false),
            }),
            at: SimInstant(0),
        });
    }

    fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::LoginItemUpdated { enabled }),
            at: SimInstant(0),
        });
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        _timeout: Duration,
    ) -> RestoreSummary {
        if let Ok(mut guard) = self.state.lock() {
            for e in entries {
                guard.hidden.insert(e.handle, false);
                guard.rects.insert(e.handle, e.restore_rect);
            }
        }
        RestoreSummary {
            restored: entries.len(),
            failed: 0,
        }
    }
}
