//! Async Tokio runtime wrapper connecting [`DaemonBrain`] + [`PlanCoordinator`] to
//! [`IpcServer`] (`IpcServiceHandler`), plus [`HeadlessMockBackend`] for `--mock-backend`
//! live UDS daemon smoke and E2E testing (`TDD.md §6.2`).

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aero_cli_args::ServerEventType;
use aero_ipc::server::IpcServiceHandler;
use aero_ipc::subscribe::SubscriberHub;
use aero_ipc::{ClientRequest, ServerAnswer, ServerEvent};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, PlatformBackend,
    PlatformEvent, PlatformWindowHandle, Point, RecoveryEntry, Rect, RestoreSummary, RpcPayload,
    SimInstant, VolumeOp, WindowHideOp, WindowShowMoveOp,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::brain::{BrainConfig, DaemonBrain, DispatchedPlanPacket, PendingReloadRequest};
use crate::config_discovery::{LoadedConfigSource, load_config_source_blocking};
use crate::coordinator::PlanCoordinator;
use crate::watcher::{CONFIG_WATCH_DEBOUNCE, ConfigWatcherHandle, spawn_config_watcher_on};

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
    ConfigReloadLoaded {
        token: CommandToken,
        result: Result<LoadedConfigSource, String>,
    },
    WatcherReady {
        watcher_epoch: u64,
        result: io::Result<ConfigWatcherHandle>,
    },
    WatcherReloadTrigger {
        watcher_epoch: u64,
    },
    WatcherReloadLoaded {
        watcher_epoch: u64,
        from_watcher: bool,
        result: Result<LoadedConfigSource, String>,
    },
    TriggerManualWatcherReload,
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

    /// Triggers an off-Brain configuration reload on the actor's runtime (safe to call from any
    /// thread, including non-Tokio callbacks, `TDD.md §6.2.2`).
    pub fn try_trigger_config_reload(&self) {
        let _ = self.tx.try_send(ActorMsg::TriggerManualWatcherReload);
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

#[derive(Default)]
struct WatcherState {
    last_synced_gen: Option<u64>,
    current_epoch: u64,
    active_handle: Option<ConfigWatcherHandle>,
    deferred_reload: Option<(u64, bool, Result<LoadedConfigSource, String>)>,
}

#[allow(clippy::too_many_lines)]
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
    let mut watcher = WatcherState::default();
    reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);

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
                        reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                        maybe_apply_deferred_watcher_reload(
                            &mut brain,
                            &mut pending_replies,
                            &coordinator,
                            &plan_feedback_tx,
                            started,
                            &mut watcher,
                        );
                    }
                    ActorMsg::IpcRequest { request_id, request, read_only, reply } => {
                        pending_replies.insert(request_id, reply);
                        brain.submit_ipc_request(request_id, request, read_only, now);
                        brain.drain_all(now);
                        flush_outputs(&mut brain, &mut pending_replies, &coordinator, &plan_feedback_tx, started);
                        reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                        maybe_apply_deferred_watcher_reload(
                            &mut brain,
                            &mut pending_replies,
                            &coordinator,
                            &plan_feedback_tx,
                            started,
                            &mut watcher,
                        );
                    }
                    ActorMsg::ConfigReloadLoaded { token, result } => {
                        brain.resume_config_reload(token, result, now);
                        flush_outputs(&mut brain, &mut pending_replies, &coordinator, &plan_feedback_tx, started);
                        reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                        maybe_apply_deferred_watcher_reload(
                            &mut brain,
                            &mut pending_replies,
                            &coordinator,
                            &plan_feedback_tx,
                            started,
                            &mut watcher,
                        );
                    }
                    ActorMsg::WatcherReady { watcher_epoch, result } => {
                        if watcher_epoch == watcher.current_epoch && should_run_config_watcher(&brain) {
                            match result {
                                Ok(handle) => watcher.active_handle = Some(handle),
                                Err(err) => {
                                    eprintln!("WARN: failed to start auto-reload-config watcher: {err}");
                                }
                            }
                        }
                    }
                    ActorMsg::WatcherReloadTrigger { watcher_epoch } => {
                        if watcher_epoch == watcher.current_epoch && should_run_config_watcher(&brain) {
                            spawn_watcher_config_load(
                                brain.explicit_config_path().map(Path::to_path_buf),
                                watcher_epoch,
                                true,
                                plan_feedback_tx.clone(),
                            );
                        }
                    }
                    ActorMsg::TriggerManualWatcherReload => {
                        if brain.is_enabled()
                            && !brain.is_read_only_daemon()
                            && !brain.is_shutdown_requested()
                        {
                            spawn_watcher_config_load(
                                brain.explicit_config_path().map(Path::to_path_buf),
                                watcher.current_epoch,
                                false,
                                plan_feedback_tx.clone(),
                            );
                        }
                    }
                    ActorMsg::WatcherReloadLoaded {
                        watcher_epoch,
                        from_watcher,
                        result,
                    } => {
                        if watcher_reload_is_still_valid(&brain, &watcher, watcher_epoch, from_watcher) {
                            if brain.has_active_transaction() {
                                watcher.deferred_reload = Some((watcher_epoch, from_watcher, result));
                            } else {
                                apply_watcher_reload_result(
                                    &mut brain,
                                    result,
                                    &mut pending_replies,
                                    &coordinator,
                                    &plan_feedback_tx,
                                    started,
                                    &mut watcher,
                                );
                            }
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
                    reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                    maybe_apply_deferred_watcher_reload(
                        &mut brain,
                        &mut pending_replies,
                        &coordinator,
                        &plan_feedback_tx,
                        started,
                        &mut watcher,
                    );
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
    drop(watcher.active_handle);
}

fn should_run_config_watcher(brain: &DaemonBrain) -> bool {
    brain.is_enabled()
        && brain.auto_reload_config_enabled()
        && !brain.is_read_only_daemon()
        && !brain.is_shutdown_requested()
        && brain.config_path().is_some()
}

fn watcher_reload_is_still_valid(
    brain: &DaemonBrain,
    watcher: &WatcherState,
    watcher_epoch: u64,
    from_watcher: bool,
) -> bool {
    watcher_epoch == watcher.current_epoch
        && brain.is_enabled()
        && !brain.is_read_only_daemon()
        && !brain.is_shutdown_requested()
        && (!from_watcher || brain.auto_reload_config_enabled())
}

/// Synchronizes the `auto-reload-config` filesystem watcher strictly on `config_generation`
/// changes (O(1) no-op otherwise), offloading `canonicalize` + `notify` setup to `spawn_blocking`
/// so the Brain actor never performs blocking FS or thread-spawn syscalls (`C1`, `H1`, `AGENTS.md §1.2`).
fn reconcile_config_watcher(
    brain: &DaemonBrain,
    tx: &mpsc::Sender<ActorMsg>,
    watcher: &mut WatcherState,
) {
    let current_gen = brain.config_generation();
    if watcher.last_synced_gen == Some(current_gen) {
        return;
    }
    watcher.last_synced_gen = Some(current_gen);
    watcher.current_epoch = watcher.current_epoch.saturating_add(1);
    watcher.active_handle = None;
    watcher.deferred_reload = None;

    if !should_run_config_watcher(brain) {
        return;
    }
    let Some(path) = brain.config_path().map(Path::to_path_buf) else {
        return;
    };
    let epoch = watcher.current_epoch;
    let expected_hash = brain.last_loaded_config_hash();
    let rt_handle = tokio::runtime::Handle::current();
    let tx_ready = tx.clone();
    let tx_trigger = tx.clone();
    let tx_race = tx.clone();
    tokio::task::spawn_blocking(move || {
        let res = spawn_config_watcher_on(&path, CONFIG_WATCH_DEBOUNCE, &rt_handle, move || {
            let _ = tx_trigger.try_send(ActorMsg::WatcherReloadTrigger {
                watcher_epoch: epoch,
            });
        });
        if res.is_ok() {
            if let Some(want_hash) = expected_hash {
                let changed_during_arm = std::fs::read(&path)
                    .is_ok_and(|bytes| *blake3::hash(&bytes).as_bytes() != want_hash);
                if changed_during_arm {
                    let _ = tx_race.try_send(ActorMsg::WatcherReloadTrigger {
                        watcher_epoch: epoch,
                    });
                }
            }
        }
        let _ = tx_ready.blocking_send(ActorMsg::WatcherReady {
            watcher_epoch: epoch,
            result: res,
        });
    });
}

fn spawn_watcher_config_load(
    explicit_path: Option<std::path::PathBuf>,
    watcher_epoch: u64,
    from_watcher: bool,
    feedback_tx: mpsc::Sender<ActorMsg>,
) {
    tokio::task::spawn_blocking(move || {
        let result = load_config_source_blocking(explicit_path.as_deref());
        let _ = feedback_tx.blocking_send(ActorMsg::WatcherReloadLoaded {
            watcher_epoch,
            from_watcher,
            result,
        });
    });
}

fn maybe_apply_deferred_watcher_reload(
    brain: &mut DaemonBrain,
    pending_replies: &mut BTreeMap<u64, oneshot::Sender<ServerAnswer>>,
    coordinator: &Arc<PlanCoordinator>,
    plan_feedback_tx: &mpsc::Sender<ActorMsg>,
    started: Instant,
    watcher: &mut WatcherState,
) {
    if brain.has_active_transaction() {
        return;
    }
    let Some((watcher_epoch, from_watcher, result)) = watcher.deferred_reload.take() else {
        return;
    };
    if watcher_reload_is_still_valid(brain, watcher, watcher_epoch, from_watcher) {
        apply_watcher_reload_result(
            brain,
            result,
            pending_replies,
            coordinator,
            plan_feedback_tx,
            started,
            watcher,
        );
    }
}

fn apply_watcher_reload_result(
    brain: &mut DaemonBrain,
    result: Result<LoadedConfigSource, String>,
    pending_replies: &mut BTreeMap<u64, oneshot::Sender<ServerAnswer>>,
    coordinator: &Arc<PlanCoordinator>,
    plan_feedback_tx: &mpsc::Sender<ActorMsg>,
    started: Instant,
    watcher: &mut WatcherState,
) {
    match result {
        Ok(loaded) => {
            let answer = brain.apply_background_config_reload(loaded);
            if answer.exit_code != 0 && !answer.stdout.is_empty() {
                eprintln!("WARN: auto-reload-config failed:\n{}", answer.stdout);
            }
            if !answer.stderr.is_empty() {
                eprintln!("WARN: auto-reload-config warnings:\n{}", answer.stderr);
            }
            flush_outputs(
                brain,
                pending_replies,
                coordinator,
                plan_feedback_tx,
                started,
            );
            reconcile_config_watcher(brain, plan_feedback_tx, watcher);
        }
        Err(err) => {
            eprintln!("WARN: auto-reload-config failed: {err}");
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
    for req in brain.take_pending_async_reloads() {
        spawn_config_reload_load(req, plan_feedback_tx.clone());
    }
}

fn spawn_config_reload_load(req: PendingReloadRequest, feedback_tx: mpsc::Sender<ActorMsg>) {
    tokio::task::spawn_blocking(move || {
        let result = load_config_source_blocking(req.explicit_path.as_deref());
        let _ = feedback_tx.blocking_send(ActorMsg::ConfigReloadLoaded {
            token: req.token,
            result,
        });
    });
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
