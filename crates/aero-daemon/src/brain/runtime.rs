//! Async Tokio runtime wrapper connecting [`DaemonBrain`] + [`PlanCoordinator`] to
//! [`IpcServer`] (`IpcServiceHandler`), plus [`HeadlessMockBackend`] for `--mock-backend`
//! live UDS daemon smoke and E2E testing (`TDD.md §6.2`).

use std::collections::{BTreeMap, VecDeque};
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
    ApplyOutcome, BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, NativeWindowStateOp,
    PlatformBackend, PlatformEvent, PlatformWindowHandle, Point, RecoveryEntry, Rect,
    RestoreSummary, RpcPayload, SimInstant, VolumeOp, WindowHideOp, WindowShowMoveOp,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::brain::{BrainConfig, DaemonBrain, PendingCoordinatorOp, PendingReloadRequest};
use crate::config_discovery::{LoadedConfigSource, load_config_source_blocking};
use crate::coordinator::PlanCoordinator;
use crate::exec::ExecDispatcher;
use crate::watcher::{CONFIG_WATCH_DEBOUNCE, ConfigWatcherHandle, spawn_config_watcher_on};

/// Bounded capacity for internal Brain actor command/event channel (`AGENTS.md §5.2`).
const ACTOR_INBOX_CAPACITY: usize = 1024;
/// Bounded capacity for the single FIFO off-Brain `PlanCoordinator` worker (`H2`, `M1`, `AGENTS.md §5.2`).
const MAX_PENDING_COORDINATOR_OPS: usize = 1024;
/// Periodic deadline sweep tick (`50 ms`) when the daemon is active.
const DEADLINE_SWEEP_INTERVAL: Duration = Duration::from_millis(50);

enum ActorMsg {
    PlatformEvent(PlatformEvent, u64),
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
        result: Result<LoadedConfigSource, String>,
    },
    TriggerManualWatcherReload,
    SettingsClosed,
    RuleWriteCompleted {
        job: Arc<super::inline::RuleWrite>,
        result: Result<[u8; 32], String>,
    },
    SetHotkeysSuspended(bool),
    RunAfterStartup,
    StopWithoutRestore,
    InitialSubscribe {
        events: Vec<ServerEventType>,
        reply: oneshot::Sender<Vec<ServerEvent>>,
    },
}

/// Handle to a running Tokio-hosted [`DaemonBrain`] actor implementing [`IpcServiceHandler`].
#[derive(Clone)]
pub struct DaemonHandle {
    #[cfg(target_os = "linux")]
    kwin_debug: Option<Arc<KwinDebug>>,
    tx: mpsc::Sender<ActorMsg>,
    lock_epoch: Arc<AtomicU64>,
    next_request_id: Arc<AtomicU64>,
    hub: Arc<SubscriberHub>,
    shutdown_tx: watch::Sender<bool>,
}

#[cfg(target_os = "linux")]
struct KwinDebug {
    coordinator: std::sync::Weak<PlanCoordinator>,
    version: String,
    read_only: bool,
}

#[cfg(target_os = "linux")]
impl KwinDebug {
    fn answer(&self, read_only: bool, stopped: bool) -> ServerAnswer {
        if self.read_only || read_only {
            return ServerAnswer::fail(
                "Command 'debug-windows' is forbidden in --read-only mode",
                &self.version,
            );
        }
        if let Some(coord) = self.coordinator.upgrade().filter(|_| !stopped) {
            if !coord
                .kwin_debug_enabled()
                .is_some_and(|v| v.load(Ordering::Acquire))
            {
                return ServerAnswer::fail(
                    "AeroGrid is disabled (run 'aerogrid enable on' to re-enable)",
                    &self.version,
                );
            }
            if let Some(snapshot) = coord.kwin_wal_timings() {
                return ServerAnswer::ok(snapshot, &self.version);
            }
        }
        ServerAnswer::fail("Daemon actor is unavailable", &self.version)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn bare_kwin_debug(request: &ClientRequest) -> bool {
    request.args == ["debug-windows"]
        && !matches!(request.window_id, aero_ipc::FieldPresence::Value(_))
        && !matches!(request.workspace, aero_ipc::FieldPresence::Value(_))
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
        cfg: BrainConfig,
        backend: Arc<dyn PlatformBackend>,
        coordinator: Arc<PlanCoordinator>,
        hub: Arc<SubscriberHub>,
        started_at: Instant,
    ) -> Self {
        Self::spawn_with_clock_origin_and_options(cfg, backend, coordinator, hub, started_at, false)
    }

    /// Spawns the Brain actor loop with synchronized clock origin and optional external shutdown
    /// restore delegation (`defer_shutdown_restore = true` on macOS `C4`, `H9`).
    #[must_use]
    pub fn spawn_with_clock_origin_and_options(
        cfg: BrainConfig,
        backend: Arc<dyn PlatformBackend>,
        coordinator: Arc<PlanCoordinator>,
        hub: Arc<SubscriberHub>,
        started_at: Instant,
        defer_shutdown_restore: bool,
    ) -> Self {
        Self::spawn_with_inline_profiles(
            cfg,
            backend,
            coordinator,
            hub,
            started_at,
            defer_shutdown_restore,
            super::InlineRuleProfiles::default(),
        )
    }

    /// Seed local rule eligibility before the actor can publish its first tray state.
    #[must_use]
    pub fn spawn_with_inline_profiles(
        mut cfg: BrainConfig,
        backend: Arc<dyn PlatformBackend>,
        coordinator: Arc<PlanCoordinator>,
        hub: Arc<SubscriberHub>,
        started_at: Instant,
        defer_shutdown_restore: bool,
        profiles: super::InlineRuleProfiles,
    ) -> Self {
        cfg.sync_plan_execution = false;
        #[cfg(target_os = "linux")]
        let kwin_debug = (cfg.profile == aero_config::TargetProfile::LinuxKde
            && coordinator.kwin_debug_enabled().is_some())
        .then(|| {
            Arc::new(KwinDebug {
                coordinator: Arc::downgrade(&coordinator),
                version: cfg.server_version_and_hash.clone(),
                read_only: cfg.read_only,
            })
        });
        if let Some(store) = &coordinator.loaded {
            if cfg.profile == aero_config::TargetProfile::LinuxX11 {
                let _ = store.x11_origin.set(started_at);
            } else if matches!(
                cfg.profile,
                aero_config::TargetProfile::LinuxGnome | aero_config::TargetProfile::LinuxKde
            ) && store.dispatch_enabled()
            {
                let _ = store.wayland_origin.set(started_at);
            }
        }
        let (tx, rx) = mpsc::channel(ACTOR_INBOX_CAPACITY);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let allow_settings = !cfg.read_only
            && (cfg.profile == aero_config::TargetProfile::LinuxX11
                || backend
                    .capabilities()
                    .contains(aero_platform::BackendCapabilities::TRAY_ICON));
        let reload_tx = tx.downgrade();
        let suspend_tx = tx.downgrade();
        let closed_tx = (cfg.profile == aero_config::TargetProfile::MacOs).then(|| tx.downgrade());
        let settings_editor = allow_settings
            .then(|| {
                crate::desktop::Editor::start(
                    move || {
                        if let Some(sender) = reload_tx.upgrade() {
                            let _ = sender.blocking_send(ActorMsg::TriggerManualWatcherReload);
                        }
                    },
                    move |suspended| {
                        if let Some(sender) = suspend_tx.upgrade() {
                            let _ = sender.blocking_send(ActorMsg::SetHotkeysSuspended(suspended));
                        }
                    },
                    move || {
                        if let Some(sender) = closed_tx.as_ref().and_then(mpsc::WeakSender::upgrade)
                        {
                            let _ = sender.blocking_send(ActorMsg::SettingsClosed);
                        }
                    },
                )
                .map_err(|e| eprintln!("Settings unavailable: {e}"))
                .ok()
            })
            .flatten();

        if let Some(editor) = &settings_editor {
            backend.set_settings_pid(editor.pid_slot());
        }
        let mut brain = DaemonBrain::new(
            cfg,
            backend,
            Arc::clone(&coordinator),
            Arc::clone(&hub),
            SimInstant(0),
        );
        brain.inline.profiles = profiles;
        if std::env::var("AEROGRID_EXPERIMENTAL_MINIMIZE").as_deref() == Ok("1") {
            brain.enable_experimental_minimize();
        }
        brain.set_defer_shutdown_restore(defer_shutdown_restore);
        brain.settings_editor = settings_editor;
        let lock_epoch = Arc::clone(&brain.inline.lock_epoch);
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
            #[cfg(target_os = "linux")]
            kwin_debug,
            tx,
            lock_epoch,
            next_request_id: Arc::new(AtomicU64::new(1)),
            hub,
            shutdown_tx,
        }
    }

    #[must_use]
    pub fn subscriber_hub(&self) -> Arc<SubscriberHub> {
        Arc::clone(&self.hub)
    }

    // Stamp unlocks at ingress, not delivery: a queued unlock must never clear a later lock.
    fn observe_session(&self, event: &PlatformEvent) -> u64 {
        match event {
            PlatformEvent::SessionLocked { .. } => self.lock_epoch.fetch_add(1, Ordering::AcqRel),
            PlatformEvent::SessionUnlocked { .. } => self.lock_epoch.load(Ordering::Acquire),
            _ => 0,
        }
    }

    /// Injects a [`PlatformEvent`] into the running Brain actor (non-blocking bounded send).
    pub async fn send_platform_event(&self, event: PlatformEvent) {
        let epoch = self.observe_session(&event);
        let _ = self.tx.send(ActorMsg::PlatformEvent(event, epoch)).await;
    }

    /// Best-effort non-blocking try-send for synchronous backend callbacks.
    pub fn try_send_platform_event(&self, event: PlatformEvent) {
        let _ = self.try_send_platform_event_or_return(event);
    }

    /// Sends a [`PlatformEvent`] from a dedicated non-Tokio OS worker thread (e.g. `aero-x11-worker`).
    ///
    /// Uses `blocking_send` for causal events so lifecycle/focus/apply/shutdown events are NEVER
    /// silently dropped under burst load, while high-rate coalescable pointer/geometry noise uses
    /// non-blocking `try_send` (`H5`).
    pub fn send_platform_event_from_os_thread(&self, event: PlatformEvent) {
        self.send_from_worker(event, || {});
    }

    fn send_from_worker(&self, event: PlatformEvent, on_full: impl FnOnce()) {
        match event {
            PlatformEvent::PointerMoved { .. }
            | PlatformEvent::WindowGeometryObserved { .. }
            | PlatformEvent::ConfigureGeometryObserved { .. }
            | PlatformEvent::ExternalDesktopSwitchRequested { .. }
            | PlatformEvent::ExternalMoveWindowToDesktopRequested { .. }
            | PlatformEvent::ExternalCloseWindowRequested { .. } => {
                let _ = self.try_send_platform_event_or_return(event);
            }
            causal => {
                let epoch = self.observe_session(&causal);
                if let Err(mpsc::error::TrySendError::Full(msg)) =
                    self.tx.try_send(ActorMsg::PlatformEvent(causal, epoch))
                {
                    on_full();
                    let _ = self.tx.blocking_send(msg);
                }
            }
        }
    }

    /// Non-blocking platform event push safe from ANY thread (including Tokio workers and the
    /// macOS Main Thread where `blocking_send` would panic or stall `AppKit`, `C2`).
    ///
    /// Returns `Err(event)` ONLY when the bounded inbox is currently full so the caller can hand
    /// off delivery asynchronously onto `rt_handle.spawn(...)`. Returns `Ok(())` if delivered or if
    /// the Brain actor has already shut down.
    #[cfg_attr(
        target_pointer_width = "64",
        expect(
            clippy::result_large_err,
            reason = "Return ownership of the original event on backpressure without allocating in the OS callback"
        )
    )]
    pub fn try_send_platform_event_or_return(
        &self,
        event: PlatformEvent,
    ) -> Result<(), PlatformEvent> {
        let epoch = self.observe_session(&event);
        match self.tx.try_send(ActorMsg::PlatformEvent(event, epoch)) {
            Err(mpsc::error::TrySendError::Full(ActorMsg::PlatformEvent(ev, _))) => Err(ev),
            Ok(())
            | Err(mpsc::error::TrySendError::Closed(_) | mpsc::error::TrySendError::Full(_)) => {
                Ok(())
            }
        }
    }

    /// Stops the Brain actor cleanly WITHOUT triggering `restore_all_windows_blocking` inside the
    /// actor loop so the caller can drain `PlanCoordinator` + stop Per-PID workers and then run a
    /// single authoritative restore pass (`C4`).
    pub async fn stop_actor_without_restore(&self) {
        // SelectionClear can already be tearing down the actor. A final send
        // can race the receiver's drop and never receive an individual reply.
        // The actor owns the sole receiver and only drops it on loop exit;
        // never close it early. Coordinator drain is a separate barrier.
        let _ = self.tx.send(ActorMsg::StopWithoutRestore).await;
        self.tx.closed().await;
    }

    /// Triggers an off-Brain configuration reload on the actor's runtime (safe to call from any
    /// thread, including non-Tokio callbacks, `TDD.md §6.2.2`).
    pub fn try_trigger_config_reload(&self) {
        let _ = self.tx.try_send(ActorMsg::TriggerManualWatcherReload);
    }

    /// Triggers one-shot `after-startup-command` execution strictly after IPC bind/serve, initial
    /// keymap installation, and initial window adoption kick-off (`H1`, `M4`).
    pub async fn trigger_after_startup(&self) {
        let _ = self.tx.send(ActorMsg::RunAfterStartup).await;
    }

    /// Requests graceful actor shutdown (invoking `ShutdownRequested` restore path).
    pub fn request_shutdown(&self) {
        let _ = self
            .tx
            .try_send(ActorMsg::PlatformEvent(PlatformEvent::ShutdownRequested, 0));
        self.shutdown_tx.send_replace(true);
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
            #[cfg(target_os = "linux")]
            if let Some(debug) = &self.kwin_debug
                && bare_kwin_debug(&request)
            {
                return debug.answer(read_only, self.tx.is_closed() || *self.shutdown_tx.borrow());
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReloadSource {
    Manual,
    Watcher,
}

#[derive(Default)]
enum ReloadState {
    #[default]
    Idle,
    Reading {
        source: ReloadSource,
        dirty: bool,
    },
    Deferred {
        source: ReloadSource,
        result: Result<LoadedConfigSource, String>,
    },
}

#[derive(Default)]
struct WatcherState {
    last_synced_gen: Option<u64>,
    current_epoch: u64,
    active_handle: Option<ConfigWatcherHandle>,
    reload: ReloadState,
}

impl WatcherState {
    // Keep one disk read in flight per epoch. A newer save makes its result unusable,
    // even if the older read finishes first. Never downgrade an explicit save to auto-only.
    fn request_reload(
        &mut self,
        source: ReloadSource,
        path: Option<&Path>,
        tx: &mpsc::Sender<ActorMsg>,
    ) {
        let source = match &mut self.reload {
            ReloadState::Reading {
                source: pending,
                dirty,
            } => {
                *dirty = true;
                if source == ReloadSource::Manual {
                    *pending = source;
                }
                return;
            }
            ReloadState::Deferred {
                source: ReloadSource::Manual,
                ..
            } => ReloadSource::Manual,
            _ => source,
        };
        self.reload = ReloadState::Reading {
            source,
            dirty: false,
        };
        spawn_watcher_config_load(path.map(Path::to_path_buf), self.current_epoch, tx.clone());
    }

    fn finish_reload(
        &mut self,
        epoch: u64,
        result: Result<LoadedConfigSource, String>,
        path: Option<&Path>,
        tx: &mpsc::Sender<ActorMsg>,
    ) {
        if epoch != self.current_epoch {
            return;
        }
        if let ReloadState::Reading { source, dirty } = std::mem::take(&mut self.reload) {
            if dirty {
                self.request_reload(source, path, tx);
            } else {
                self.reload = ReloadState::Deferred { source, result };
            }
        }
    }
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
    let exec_dispatcher = ExecDispatcher::spawn();
    let coord_dispatcher =
        CoordinatorDispatcher::spawn(Arc::clone(&coordinator), plan_feedback_tx.clone(), started);
    let mut watcher = WatcherState::default();
    reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);

    loop {
        tokio::select! {
            maybe_msg = rx.recv() => {
                let Some(msg) = maybe_msg else {
                    break;
                };
                let now = sim_now(started);
                // An inbox completion or Settings action can win the select over a due sweep.
                brain.expire_rule_write(now);
                match msg {
                    ActorMsg::PlatformEvent(ev, epoch) => {
                        let is_shutdown = matches!(ev, PlatformEvent::ShutdownRequested);
                        if matches!(ev, PlatformEvent::TrayAction { action: aero_platform::TrayAction::ReloadConfig, .. })
                            && brain.profile == aero_config::TargetProfile::MacOs && !brain.is_enabled() && can_reload_manual(&brain) {
                            watcher.request_reload(ReloadSource::Manual, brain.explicit_config_path(), &plan_feedback_tx);
                        }
                        brain.push_observed_platform_event(ev, epoch);
                        brain.drain_all(now);
                        flush_outputs(&mut brain, &mut pending_replies, &coord_dispatcher, &plan_feedback_tx, &exec_dispatcher);
                        if is_shutdown {
                            break;
                        }
                        reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                        maybe_apply_deferred_watcher_reload(
                            &mut brain,
                            &mut pending_replies,
                            &coord_dispatcher,
                            &plan_feedback_tx,
                            &exec_dispatcher,
                            &mut watcher,
                        );
                    }
                    ActorMsg::IpcRequest { request_id, request, read_only, reply } => {
                        pending_replies.insert(request_id, reply);
                        brain.submit_ipc_request(request_id, request, read_only, now);
                        brain.drain_all(now);
                        flush_outputs(&mut brain, &mut pending_replies, &coord_dispatcher, &plan_feedback_tx, &exec_dispatcher);
                        reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                        maybe_apply_deferred_watcher_reload(
                            &mut brain,
                            &mut pending_replies,
                            &coord_dispatcher,
                            &plan_feedback_tx,
                            &exec_dispatcher,
                            &mut watcher,
                        );
                    }
                    ActorMsg::ConfigReloadLoaded { token, result } => {
                        brain.resume_config_reload(token, result, now);
                        flush_outputs(&mut brain, &mut pending_replies, &coord_dispatcher, &plan_feedback_tx, &exec_dispatcher);
                        reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                        maybe_apply_deferred_watcher_reload(
                            &mut brain,
                            &mut pending_replies,
                            &coord_dispatcher,
                            &plan_feedback_tx,
                            &exec_dispatcher,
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
                            watcher.request_reload(ReloadSource::Watcher, brain.explicit_config_path(), &plan_feedback_tx);
                        }
                    }
                    ActorMsg::TriggerManualWatcherReload => {
                        if can_reload_manual(&brain) {
                            watcher.request_reload(ReloadSource::Manual, brain.explicit_config_path(), &plan_feedback_tx);
                        }
                    }
                    ActorMsg::SettingsClosed => brain.sync_tray_state(),
                    ActorMsg::RuleWriteCompleted { job, result } => {
                        if brain.rule_write_completed(&job, result) && can_reload_manual(&brain) {
                            watcher.request_reload(ReloadSource::Manual, brain.explicit_config_path(), &plan_feedback_tx);
                        }
                    }
                    ActorMsg::SetHotkeysSuspended(suspended) => {
                        brain.set_hotkeys_suspended(suspended);
                        flush_outputs(&mut brain, &mut pending_replies, &coord_dispatcher, &plan_feedback_tx, &exec_dispatcher);
                    }
                    ActorMsg::RunAfterStartup => {
                        if brain.enqueue_after_startup_command() {
                            brain.drain_all(now);
                            flush_outputs(&mut brain, &mut pending_replies, &coord_dispatcher, &plan_feedback_tx, &exec_dispatcher);
                            reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                            maybe_apply_deferred_watcher_reload(
                                &mut brain,
                                &mut pending_replies,
                                &coord_dispatcher,
                                &plan_feedback_tx,
                                &exec_dispatcher,
                                &mut watcher,
                            );
                        }
                    }
                    ActorMsg::WatcherReloadLoaded {
                        watcher_epoch,
                        result,
                    } => {
                        if can_reload_manual(&brain) {
                            watcher.finish_reload(watcher_epoch, result, brain.explicit_config_path(), &plan_feedback_tx);
                            maybe_apply_deferred_watcher_reload(
                                &mut brain,
                                &mut pending_replies,
                                &coord_dispatcher,
                                &plan_feedback_tx,
                                &exec_dispatcher,
                                &mut watcher,
                            );
                        }
                    }
                    ActorMsg::StopWithoutRestore => break,
                    ActorMsg::InitialSubscribe { events, reply } => {
                        let initial = brain.initial_subscribe_events(&events);
                        let _ = reply.send(initial);
                    }
                }
            }
            // Only this actor arms deadlines. Each inbox event re-evaluates
            // the guard; Skip prevents a backlog after an idle interval.
            _ = sweep.tick(), if brain.has_pending_deadlines() => {
                let now = sim_now(started);
                brain.expire_deadlines(now);
                flush_outputs(&mut brain, &mut pending_replies, &coord_dispatcher, &plan_feedback_tx, &exec_dispatcher);
                reconcile_config_watcher(&brain, &plan_feedback_tx, &mut watcher);
                maybe_apply_deferred_watcher_reload(
                    &mut brain,
                    &mut pending_replies,
                    &coord_dispatcher,
                    &plan_feedback_tx,
                    &exec_dispatcher,
                    &mut watcher,
                );
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let now = sim_now(started);
                    brain.push_platform_event(PlatformEvent::ShutdownRequested);
                    brain.drain_all(now);
                    flush_outputs(&mut brain, &mut pending_replies, &coord_dispatcher, &plan_feedback_tx, &exec_dispatcher);
                    break;
                }
            }
        }
    }
    // Both autonomous shutdown and StopWithoutRestore reach this point.
    // Publish before receiver destruction releases stop_actor_without_restore.
    brain.inline.cancel();
    brain.handoff_loaded();
    drop(coord_dispatcher);
    drop(watcher.active_handle);
}

fn should_run_config_watcher(brain: &DaemonBrain) -> bool {
    can_reload_watcher(brain) && brain.auto_reload_config_enabled() && brain.config_path().is_some()
}

fn can_reload_manual(brain: &DaemonBrain) -> bool {
    !brain.is_read_only_daemon() && !brain.is_shutdown_requested()
}

fn can_reload_watcher(brain: &DaemonBrain) -> bool {
    brain.is_enabled() && can_reload_manual(brain)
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
    // A concurrent IPC reload can change the generation while a save is pending.
    // Re-read against the new generation; never replay bytes from the old one.
    if matches!(
        std::mem::take(&mut watcher.reload),
        ReloadState::Reading {
            source: ReloadSource::Manual,
            ..
        } | ReloadState::Deferred {
            source: ReloadSource::Manual,
            ..
        }
    ) && can_reload_manual(brain)
    {
        watcher.request_reload(ReloadSource::Manual, brain.explicit_config_path(), tx);
    }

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
        if res.is_ok()
            && let Some(want_hash) = expected_hash
        {
            let changed_during_arm = std::fs::read(&path)
                .is_ok_and(|bytes| *blake3::hash(&bytes).as_bytes() != want_hash);
            if changed_during_arm {
                let _ = tx_race.try_send(ActorMsg::WatcherReloadTrigger {
                    watcher_epoch: epoch,
                });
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
    feedback_tx: mpsc::Sender<ActorMsg>,
) {
    tokio::task::spawn_blocking(move || {
        let result = load_config_source_blocking(explicit_path.as_deref());
        let _ = feedback_tx.blocking_send(ActorMsg::WatcherReloadLoaded {
            watcher_epoch,
            result,
        });
    });
}

fn maybe_apply_deferred_watcher_reload(
    brain: &mut DaemonBrain,
    pending_replies: &mut BTreeMap<u64, oneshot::Sender<ServerAnswer>>,
    coord_dispatcher: &CoordinatorDispatcher,
    plan_feedback_tx: &mpsc::Sender<ActorMsg>,
    exec_dispatcher: &ExecDispatcher,
    watcher: &mut WatcherState,
) {
    if brain.has_active_transaction() || !matches!(watcher.reload, ReloadState::Deferred { .. }) {
        return;
    }
    if let ReloadState::Deferred { source, result } = std::mem::take(&mut watcher.reload)
        && match source {
            ReloadSource::Manual => can_reload_manual(brain),
            ReloadSource::Watcher => {
                can_reload_watcher(brain) && brain.auto_reload_config_enabled()
            }
        }
    {
        apply_watcher_reload_result(
            brain,
            result,
            source == ReloadSource::Manual,
            pending_replies,
            coord_dispatcher,
            plan_feedback_tx,
            exec_dispatcher,
            watcher,
        );
        if source == ReloadSource::Manual {
            brain.finish_rule_reload();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_watcher_reload_result(
    brain: &mut DaemonBrain,
    result: Result<LoadedConfigSource, String>,
    allow_when_disabled: bool,
    pending_replies: &mut BTreeMap<u64, oneshot::Sender<ServerAnswer>>,
    coord_dispatcher: &CoordinatorDispatcher,
    plan_feedback_tx: &mpsc::Sender<ActorMsg>,
    exec_dispatcher: &ExecDispatcher,
    watcher: &mut WatcherState,
) {
    match result {
        Ok(loaded) => {
            let answer = brain.apply_background_config_reload(loaded, allow_when_disabled);
            if answer.exit_code != 0 && !answer.stdout.is_empty() {
                eprintln!("WARN: auto-reload-config failed:\n{}", answer.stdout);
            }
            if !answer.stderr.is_empty() {
                eprintln!("WARN: auto-reload-config warnings:\n{}", answer.stderr);
            }
            flush_outputs(
                brain,
                pending_replies,
                coord_dispatcher,
                plan_feedback_tx,
                exec_dispatcher,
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
    coord_dispatcher: &CoordinatorDispatcher,
    plan_feedback_tx: &mpsc::Sender<ActorMsg>,
    exec_dispatcher: &ExecDispatcher,
) {
    if let Some(job) = brain.take_rule_write() {
        let tx = plan_feedback_tx.clone();
        let started = coord_dispatcher.started;
        tokio::task::spawn_blocking(move || {
            let result = std::panic::catch_unwind(|| job.save_at(|| sim_now(started)))
                .unwrap_or_else(|_| Err("Could not save app rule.".into()));
            let _ = tx.blocking_send(ActorMsg::RuleWriteCompleted { job, result });
        });
    }
    for completed in brain.take_completed_ipc() {
        if let Some(tx) = pending_replies.remove(&completed.request_id) {
            let _ = tx.send(completed.answer);
        }
    }
    let coord_ops = brain.take_pending_coordinator_ops();
    if !brain.is_shutdown_requested() {
        for op in coord_ops {
            coord_dispatcher.enqueue(op);
        }
    }
    for req in brain.take_pending_async_reloads() {
        spawn_config_reload_load(req, plan_feedback_tx.clone());
    }
    let exec_jobs = brain.take_pending_exec_jobs();
    if !brain.is_shutdown_requested() {
        for job in exec_jobs {
            exec_dispatcher.try_dispatch(job);
        }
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

/// Single FIFO off-Brain worker executing every [`PendingCoordinatorOp`] strictly in submission
/// order so plans, WAL remaps, deferred native window states, and `enable off` WAL prunes can
/// never overtake each other (`H2`, `M1`).
struct CoordinatorDispatcher {
    started: Instant,
    tx: mpsc::Sender<PendingCoordinatorOp>,
}

impl CoordinatorDispatcher {
    fn spawn(
        coordinator: Arc<PlanCoordinator>,
        feedback_tx: mpsc::Sender<ActorMsg>,
        started: Instant,
    ) -> Self {
        let (tx, rx) = mpsc::channel(MAX_PENDING_COORDINATOR_OPS);
        let _task = tokio::spawn(run_coordinator_worker(
            coordinator,
            rx,
            feedback_tx,
            started,
        ));
        Self { started, tx }
    }

    fn enqueue(&self, op: PendingCoordinatorOp) {
        if let Err(err) = self.tx.try_send(op) {
            match err {
                mpsc::error::TrySendError::Full(_) => {
                    eprintln!(
                        "WARN: coordinator queue full ({MAX_PENDING_COORDINATOR_OPS}); dropping op"
                    );
                }
                mpsc::error::TrySendError::Closed(_) => {}
            }
        }
    }
}

async fn run_coordinator_worker(
    coordinator: Arc<PlanCoordinator>,
    mut rx: mpsc::Receiver<PendingCoordinatorOp>,
    feedback_tx: mpsc::Sender<ActorMsg>,
    started: Instant,
) {
    while let Some(op) = rx.recv().await {
        match op {
            PendingCoordinatorOp::RetireX11(receipt, ack) => {
                Arc::clone(&coordinator)
                    .retire_async(receipt, Some(ack))
                    .await;
            }
            PendingCoordinatorOp::QueryGnomePointer {
                epoch,
                plan_id,
                flushed,
                token,
            } => {
                if !coordinator
                    .query_gnome_pointer(epoch, plan_id, flushed, token)
                    .await
                {
                    let _ = feedback_tx
                        .send(ActorMsg::PlatformEvent(
                            PlatformEvent::RpcResult {
                                token,
                                result: Err(aero_platform::PlatformError::BridgeDisconnected),
                                at: sim_now(started),
                            },
                            0,
                        ))
                        .await;
                }
            }
            PendingCoordinatorOp::ConfirmDestroy(receipt) => {
                Arc::clone(&coordinator)
                    .confirm_destroy_async(receipt)
                    .await;
            }
            PendingCoordinatorOp::ConfirmShow(receipt) => {
                Arc::clone(&coordinator).confirm_show_async(receipt).await;
            }
            PendingCoordinatorOp::ExecutePlan(mut packet) => {
                let after_states = std::mem::take(&mut packet.after_plan_native_states);
                let outcomes = Arc::clone(&coordinator).execute_packet_async(*packet).await;
                for (token, handle, state_op) in after_states {
                    coordinator
                        .dispatch_native_window_state_serialized(token, handle, state_op, None)
                        .await;
                }
                for outcome in outcomes {
                    if feedback_tx
                        .send(ActorMsg::PlatformEvent(
                            PlatformEvent::ApplyOutcome {
                                outcome,
                                at: sim_now(started),
                            },
                            0,
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            PendingCoordinatorOp::RemapHandle(remap) => {
                Arc::clone(&coordinator)
                    .remap_handle_async(
                        remap.watermark_plan_id,
                        remap.old_handle,
                        remap.new_handle,
                        remap.wal_seq,
                        remap.monitors,
                        remap.now_ms,
                    )
                    .await;
            }
            PendingCoordinatorOp::SetNativeWindowState {
                lifetime,
                token,
                handle,
                op,
            } => {
                coordinator
                    .dispatch_native_window_state_serialized(token, handle, op, lifetime)
                    .await;
            }
            PendingCoordinatorOp::PruneAllHidden {
                retain_gnome,
                wal_seq,
                monitors,
                now_ms,
            } => {
                Arc::clone(&coordinator)
                    .prune_all_hidden_async(wal_seq, monitors, now_ms, retain_gnome)
                    .await;
            }
        }
    }
}

fn sim_now(started: Instant) -> SimInstant {
    let us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    SimInstant(us)
}

/// Self-acknowledging headless [`PlatformBackend`] used by `aerogrid-daemon --mock-backend` so real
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
    native_fullscreen: BTreeMap<PlatformWindowHandle, bool>,
    native_minimized: BTreeMap<PlatformWindowHandle, bool>,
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
        if let Ok(guard) = self.feedback.lock()
            && let Some(handle) = guard.as_ref()
        {
            handle.try_send_platform_event(event);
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

    fn set_native_window_state_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) {
        let (changed, active, state_ev) = if let Ok(mut guard) = self.state.lock() {
            match op {
                NativeWindowStateOp::SetFullscreen(desired) => {
                    let cur = guard
                        .native_fullscreen
                        .get(&handle)
                        .copied()
                        .unwrap_or(false);
                    let target = desired.unwrap_or(!cur);
                    let changed = target != cur;
                    guard.native_fullscreen.insert(handle, target);
                    (
                        changed,
                        target,
                        changed.then_some(PlatformEvent::WindowStateChanged {
                            handle,
                            is_native_fullscreen: Some(target),
                            is_minimized: None,
                            is_app_hidden: None,
                            at: SimInstant(0),
                        }),
                    )
                }
                NativeWindowStateOp::Minimize => {
                    let cur = guard
                        .native_minimized
                        .get(&handle)
                        .copied()
                        .unwrap_or(false);
                    let changed = !cur;
                    guard.native_minimized.insert(handle, true);
                    (
                        changed,
                        true,
                        changed.then_some(PlatformEvent::WindowStateChanged {
                            handle,
                            is_native_fullscreen: None,
                            is_minimized: Some(true),
                            is_app_hidden: None,
                            at: SimInstant(0),
                        }),
                    )
                }
            }
        } else {
            (false, false, None)
        };
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::NativeWindowStateApplied { changed, active }),
            at: SimInstant(0),
        });
        if let Some(ev) = state_ev {
            self.emit(ev);
        }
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

/// Bounded overflow capacity for [`FifoPlatformEventSink`] (`AGENTS.md §5.2`, `H2`).
const MAX_FIFO_OVERFLOW_EVENTS: usize = 2048;

enum FifoSinkState {
    Buffering {
        events: VecDeque<(PlatformEvent, u64)>,
        lock_epoch: u64,
    },
    Attached {
        handle: DaemonHandle,
        rt_handle: tokio::runtime::Handle,
        on_shutdown: Arc<dyn Fn() + Send + Sync>,
        overflow: VecDeque<(PlatformEvent, u64)>,
        drainer_active: bool,
    },
}

/// Strict causal FIFO non-blocking event sink safe from OS Main Threads and Tokio workers (`C2`, `H2`).
///
/// Guarantees:
/// - Never calls `blocking_send` (never panics inside Tokio or stalls macOS `AppKit`).
/// - Whenever the Brain inbox is momentarily full, buffers causal events into a single bounded
///   `VecDeque` drained by at most ONE Tokio task, preventing later events (e.g. `WindowDestroyed`)
///   from overtaking earlier events (e.g. `WindowCreated`) and preventing unbounded task spawning.
/// - Drops high-rate coalescable `PointerMoved`/`WindowGeometryObserved` under backpressure.
pub struct FifoPlatformEventSink {
    state: Mutex<FifoSinkState>,
}

impl std::fmt::Debug for FifoPlatformEventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FifoPlatformEventSink")
            .finish_non_exhaustive()
    }
}

impl FifoPlatformEventSink {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FifoSinkState::Buffering {
                events: VecDeque::new(),
                lock_epoch: 0,
            }),
        })
    }

    fn is_coalescable_noise(ev: &PlatformEvent) -> bool {
        matches!(
            ev,
            PlatformEvent::PointerMoved { .. }
                | PlatformEvent::WindowGeometryObserved { .. }
                | PlatformEvent::ConfigureGeometryObserved { .. }
                | PlatformEvent::HotkeyRepeat { .. }
        )
    }

    fn make_room(events: &mut VecDeque<(PlatformEvent, u64)>) {
        if events.len() < MAX_FIFO_OVERFLOW_EVENTS {
            return;
        }
        // A lock epoch survives eviction. Keep its latest acknowledgment too:
        // when a lifecycle event reaches the front, evict the next ordinary
        // event until a newer lifecycle event is adjacent. Both removals are O(1).
        let lifecycle = |(event, _): &(PlatformEvent, u64)| {
            matches!(
                event,
                PlatformEvent::SessionLocked { .. } | PlatformEvent::SessionUnlocked { .. }
            )
        };
        let protect_front =
            events.front().is_some_and(lifecycle) && !events.get(1).is_some_and(lifecycle);
        events.remove(usize::from(protect_front));
    }

    /// Pushes a [`PlatformEvent`] without blocking while preserving strict causal FIFO ordering (`H2`).
    pub fn push(self: &Arc<Self>, ev: PlatformEvent) {
        let is_shutdown = matches!(ev, PlatformEvent::ShutdownRequested);
        let mut spawn_drainer: Option<(DaemonHandle, tokio::runtime::Handle)> = None;
        let mut shutdown_cb: Option<Arc<dyn Fn() + Send + Sync>> = None;

        {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            match &mut *guard {
                FifoSinkState::Buffering { events, lock_epoch } => {
                    // A startup lock must survive even eviction of its FIFO entry.
                    if matches!(ev, PlatformEvent::SessionLocked { .. }) {
                        *lock_epoch = lock_epoch.wrapping_add(1);
                    }
                    if events.len() < MAX_FIFO_OVERFLOW_EVENTS || !Self::is_coalescable_noise(&ev) {
                        Self::make_room(events);
                        events.push_back((ev, *lock_epoch));
                    }
                    return;
                }
                FifoSinkState::Attached {
                    handle,
                    rt_handle,
                    on_shutdown,
                    overflow,
                    drainer_active,
                } => {
                    let epoch = handle.observe_session(&ev);
                    if is_shutdown {
                        shutdown_cb = Some(Arc::clone(on_shutdown));
                    }
                    // If any overflow events are already queued, NEVER bypass via `try_send` (`H2`)!
                    if !overflow.is_empty() || *drainer_active {
                        if !Self::is_coalescable_noise(&ev) {
                            Self::make_room(overflow);
                            overflow.push_back((ev, epoch));
                        }
                        if !*drainer_active {
                            *drainer_active = true;
                            spawn_drainer = Some((handle.clone(), rt_handle.clone()));
                        }
                    } else if let Err(mpsc::error::TrySendError::Full(ActorMsg::PlatformEvent(
                        unsent,
                        _,
                    ))) = handle.tx.try_send(ActorMsg::PlatformEvent(ev, epoch))
                        && !Self::is_coalescable_noise(&unsent)
                    {
                        overflow.push_back((unsent, epoch));
                        *drainer_active = true;
                        spawn_drainer = Some((handle.clone(), rt_handle.clone()));
                    }
                }
            }
        }

        if let Some((handle, rt_handle)) = spawn_drainer {
            let sink = Arc::clone(self);
            rt_handle.spawn(async move {
                sink.run_single_drainer(handle).await;
            });
        }
        if let Some(cb) = shutdown_cb {
            cb();
        }
    }

    async fn run_single_drainer(&self, handle: DaemonHandle) {
        loop {
            let next_ev = {
                let Ok(mut guard) = self.state.lock() else {
                    return;
                };
                match &mut *guard {
                    FifoSinkState::Attached {
                        overflow,
                        drainer_active,
                        ..
                    } => {
                        if let Some(ev) = overflow.pop_front() {
                            Some(ev)
                        } else {
                            *drainer_active = false;
                            None
                        }
                    }
                    FifoSinkState::Buffering { .. } => return,
                }
            };
            let Some((ev, epoch)) = next_ev else {
                return;
            };
            let _ = handle.tx.send(ActorMsg::PlatformEvent(ev, epoch)).await;
        }
    }

    /// Drains all startup-buffered events in strict FIFO order and switches to attached delivery.
    pub async fn attach(
        &self,
        handle: DaemonHandle,
        rt_handle: tokio::runtime::Handle,
        on_shutdown: Arc<dyn Fn() + Send + Sync>,
    ) {
        // Observe the entire startup backlog before the first send can yield. While
        // it drains, new arrivals already use the attached handle's lifecycle fence.
        let (batch, base) = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let FifoSinkState::Buffering { events, lock_epoch } = &mut *guard else {
                return;
            };
            let base = handle.lock_epoch.fetch_add(*lock_epoch, Ordering::AcqRel);
            let batch = std::mem::take(events);
            *guard = FifoSinkState::Attached {
                handle: handle.clone(),
                rt_handle,
                on_shutdown: Arc::clone(&on_shutdown),
                overflow: VecDeque::new(),
                drainer_active: true,
            };
            (batch, base)
        };
        for (ev, epoch) in batch {
            let epoch = epoch.wrapping_add(base);
            let is_shutdown = matches!(ev, PlatformEvent::ShutdownRequested);
            let _ = handle.tx.send(ActorMsg::PlatformEvent(ev, epoch)).await;
            if is_shutdown {
                on_shutdown();
            }
        }
        self.run_single_drainer(handle).await;
    }
}

#[cfg(test)]
mod fifo_sink_tests {
    use super::*;

    #[tokio::test]
    async fn newer_manual_saves_supersede_inflight_and_deferred_reads_without_a_watcher()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("aerogrid.toml");
        let (tx, mut rx) = mpsc::channel(8);
        let mut watcher = WatcherState::default();
        let save = |value, watcher: &mut WatcherState| -> io::Result<()> {
            std::fs::write(
                &path,
                format!("auto-reload-config = false\naccordion-padding = {value}\n"),
            )?;
            watcher.request_reload(ReloadSource::Manual, Some(&path), &tx);
            Ok(())
        };

        save(1, &mut watcher)?;
        // Hold the first disk result at the actor boundary while two more saves arrive.
        let Some(ActorMsg::WatcherReloadLoaded {
            watcher_epoch,
            result,
        }) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await?
        else {
            return Err("missing first read".into());
        };
        assert!(
            result
                .as_ref()
                .is_ok_and(|source| source.raw_toml.contains("padding = 1"))
        );
        save(2, &mut watcher)?;
        save(3, &mut watcher)?;
        watcher.finish_reload(watcher_epoch, result, Some(&path), &tx);
        assert!(matches!(
            watcher.reload,
            ReloadState::Reading { dirty: false, .. }
        ));

        // A Lane-2 transaction can also keep the fresh result deferred until another save.
        for value in [3, 4] {
            if value == 4 {
                save(value, &mut watcher)?;
            }
            let Some(ActorMsg::WatcherReloadLoaded {
                watcher_epoch,
                result,
            }) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await?
            else {
                return Err("missing coalesced read".into());
            };
            watcher.finish_reload(watcher_epoch, result, Some(&path), &tx);
            let ReloadState::Deferred {
                source: ReloadSource::Manual,
                result: Ok(loaded),
            } = &watcher.reload
            else {
                return Err("latest manual save was dropped".into());
            };
            assert_eq!(loaded.raw_toml, std::fs::read_to_string(&path)?);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn kwin_snapshot_uses_authenticated_ipc_even_with_a_full_undrained_inbox()
    -> Result<(), Box<dyn std::error::Error>> {
        use aero_ipc::client::{IpcClient, IpcClientConfig};
        use aero_ipc::server::{IpcServer, IpcServerConfig};
        let coord = Arc::new(
            PlanCoordinator::new(
                Arc::new(HeadlessMockBackend::new(BackendCapabilities::empty())),
                Arc::new(crate::FaultWalWriter::new()),
                crate::PlanCoordinatorConfig::default(),
            )
            .with_kwin_wal_timings(Arc::default()),
        );
        let enabled = coord.kwin_debug_enabled().ok_or("missing debug flag")?;
        let tmp = tempfile::tempdir()?;
        for (index, (daemon_ro, connection_ro, active)) in [
            (false, false, true),
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ]
        .into_iter()
        .enumerate()
        {
            enabled.store(active, Ordering::Release);
            let socket = tmp.path().join(format!("run{index}/s.sock"));
            let mut cfg = IpcServerConfig::new(socket.clone(), "test");
            cfg.read_only = connection_ro;
            let hub = SubscriberHub::new();
            let server = IpcServer::bind(cfg, hub.clone())?;
            let (tx, _rx) = mpsc::channel(1);
            let _full = tx.try_reserve().map_err(|_| "inbox")?;
            let handle = Arc::new(DaemonHandle {
                kwin_debug: Some(Arc::new(KwinDebug {
                    coordinator: Arc::downgrade(&coord),
                    version: "test".into(),
                    read_only: daemon_ro,
                })),
                tx: tx.clone(),
                lock_epoch: Arc::default(),
                next_request_id: Arc::new(AtomicU64::new(1)),
                hub,
                shutdown_tx: watch::channel(false).0,
            });
            let (stop, done) = watch::channel(false);
            let task = tokio::spawn(async move { server.serve(handle, done).await });
            let answer = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::task::spawn_blocking(move || {
                    IpcClient::new(IpcClientConfig::new(socket)).send_request(&ClientRequest::new(
                        vec!["debug-windows".into()],
                        String::new(),
                        None,
                        None,
                    ))
                }),
            )
            .await???;
            assert_eq!(answer.exit_code == 0, index == 0);
            if index == 0 {
                let data: serde_json::Value = serde_json::from_str(&answer.stdout)?;
                assert_eq!(data["attempts"], serde_json::json!([]));
            } else {
                assert_eq!(answer.stdout, "");
            }
            stop.send(true)?;
            task.await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn x11_full_coordinator_does_not_acknowledge_lost_retirement() {
        use crate::coordinator::RetirementReceipt;
        let (tx, rx) = mpsc::channel(1);
        let dispatcher = CoordinatorDispatcher {
            started: Instant::now(),
            tx,
        };
        let receipt = RetirementReceipt {
            handle: aero_platform::PlatformWindowHandle(10),
            lifetime: Some([1; 4]),
            pid: 100,
            start: 1100,
            wal_seq: 1,
            monitors: vec![],
            now_ms: 0,
        };
        let backend = Arc::new(aero_platform::mock::MockPlatformBackend::new(
            aero_platform::BackendCapabilities::empty(),
        ));
        let coord = Arc::new(PlanCoordinator::new(
            backend,
            Arc::new(crate::FaultWalWriter::new()),
            crate::PlanCoordinatorConfig::default(),
        ));
        let (feedback, _rx) = mpsc::channel(1);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        dispatcher.enqueue(PendingCoordinatorOp::ConfirmDestroy(receipt.clone()));
        dispatcher.enqueue(PendingCoordinatorOp::RetireX11(
            receipt.clone(),
            Arc::clone(&done),
        ));
        assert_eq!(Arc::strong_count(&done), 1);
        let worker = tokio::spawn(run_coordinator_worker(coord, rx, feedback, Instant::now()));
        assert!(dispatcher.tx.reserve().await.is_ok());
        assert!(!done.load(Ordering::Acquire));
        dispatcher.enqueue(PendingCoordinatorOp::RetireX11(receipt, Arc::clone(&done)));
        drop(dispatcher);
        assert!(worker.await.is_ok());
        assert!(done.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn x11_causal_handoffs_and_restore_survive_full_actor_inbox() {
        let (tx, mut rx) = mpsc::channel(1);
        let handle = DaemonHandle {
            #[cfg(target_os = "linux")]
            kwin_debug: None,
            tx,
            lock_epoch: Arc::default(),
            next_request_id: Arc::new(AtomicU64::new(1)),
            hub: SubscriberHub::new(),
            shutdown_tx: watch::channel(false).0,
        };
        let window = aero_platform::PlatformWindowHandle(10);
        let at = SimInstant(1);
        let events = [
            PlatformEvent::X11Minimized {
                handle: window,
                previous: [1; 4],
                lifetime: [2; 4],
                at,
            },
            PlatformEvent::X11Minimized {
                handle: window,
                previous: [2; 4],
                lifetime: [3; 4],
                at,
            },
            PlatformEvent::ExternalActivateWindowRequested { handle: window, at },
        ];
        handle.send_platform_event_from_os_thread(PlatformEvent::SessionUnlocked { at });
        let pending = events.clone();
        let (blocked, mut admission) = mpsc::channel(1);
        let writer = tokio::task::spawn_blocking(move || {
            for event in pending {
                handle.send_from_worker(event, || {
                    assert!(blocked.try_send(()).is_ok());
                });
            }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut expected = PlatformEvent::SessionUnlocked { at };
            for event in events {
                assert_eq!(admission.recv().await, Some(()));
                assert!(matches!(rx.recv().await, Some(ActorMsg::PlatformEvent(actual, _)) if actual == expected));
                expected = event;
            }
            assert!(matches!(rx.recv().await, Some(ActorMsg::PlatformEvent(actual, _)) if actual == expected));
            assert!(writer.await.is_ok());
        }).await.unwrap_or_else(|_| panic!("worker delivery stalled"));
    }

    #[tokio::test]
    async fn lock_ingress_fences_writes_before_fifo_or_actor_delivery()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::brain::inline_tests::{CONFIG, setup, submit};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        std::fs::write(&path, CONFIG)?;
        for case in ["full", "ready", "startup"] {
            let (mut brain, mut edit) = setup(&path)?;
            let (tx, mut rx) = mpsc::channel(1);
            let handle = DaemonHandle {
                #[cfg(target_os = "linux")]
                kwin_debug: None,
                tx,
                lock_epoch: Arc::clone(&brain.inline.lock_epoch),
                next_request_id: Arc::new(AtomicU64::new(1)),
                hub: SubscriberHub::new(),
                shutdown_tx: watch::channel(false).0,
            };
            let sink = FifoPlatformEventSink::new();
            submit(&mut brain, &edit);
            let job = brain.take_rule_write().ok_or("missing write")?;
            let lock = PlatformEvent::SessionLocked { at: SimInstant(25) };
            if case == "startup" {
                sink.push(lock.clone());
            }
            sink.attach(handle, tokio::runtime::Handle::current(), Arc::new(|| {}))
                .await;
            if case == "full" {
                sink.push(PlatformEvent::FullRefreshRequested { epoch: 1 });
            }
            if case != "startup" {
                sink.push(lock);
            }
            // The actor has consumed nothing, even when the lock fit in its inbox.
            let result = job.save();
            assert!(result.is_err(), "commit survived queued lock ({case})");
            assert_eq!(std::fs::read_to_string(&path)?, CONFIG);
            assert!(!brain.rule_write_completed(&job, result));
            edit.request_id += 1;
            submit(&mut brain, &edit);
            assert!(
                brain.take_rule_write().is_none(),
                "admitted behind pending lock"
            );
            assert!(brain.settings_snapshot_for(None, false).is_none());

            // Even after an unlock and live activity, a newer queued lock must
            // keep admission closed. Only the final unlock can release it.
            sink.push(PlatformEvent::SessionUnlocked { at: SimInstant(26) });
            sink.push(PlatformEvent::SessionLocked { at: SimInstant(27) });
            sink.push(PlatformEvent::SessionUnlocked { at: SimInstant(28) });
            if case == "full" {
                assert!(matches!(
                    rx.try_recv()?,
                    ActorMsg::PlatformEvent(PlatformEvent::FullRefreshRequested { .. }, _)
                ));
            }
            for at in 25..=28 {
                let Some(ActorMsg::PlatformEvent(event, epoch)) =
                    tokio::time::timeout(Duration::from_secs(3), rx.recv()).await?
                else {
                    return Err("missing lifecycle event".into());
                };
                brain.push_observed_platform_event(event, epoch);
                brain.drain_all(SimInstant(at));
                brain.auto_unlock_on_live_activity();
                assert_eq!(brain.local_tray_details().locked, at != 28);
                assert_eq!(brain.settings_snapshot_for(None, false).is_some(), at == 28);
            }
        }
        Ok(())
    }

    #[test]
    fn causal_overflow_preserves_the_latest_unlock_and_its_epoch() {
        let sink = FifoPlatformEventSink::new();
        sink.push(PlatformEvent::SessionLocked { at: SimInstant(1) });
        sink.push(PlatformEvent::SessionUnlocked { at: SimInstant(2) });
        for epoch in 0..MAX_FIFO_OVERFLOW_EVENTS {
            sink.push(PlatformEvent::FullRefreshRequested {
                epoch: epoch as u64,
            });
        }
        let guard = sink
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let FifoSinkState::Buffering { events, .. } = &*guard else {
            panic!("unexpected attached state")
        };
        assert_eq!(events.len(), MAX_FIFO_OVERFLOW_EVENTS);
        assert!(matches!(
            events.front(),
            Some((PlatformEvent::SessionUnlocked { .. }, 1))
        ));
    }

    #[test]
    fn mac_repeat_cannot_evict_session_lock() {
        let sink = FifoPlatformEventSink::new();
        sink.push(PlatformEvent::SessionLocked { at: SimInstant(1) });
        for epoch in 1..MAX_FIFO_OVERFLOW_EVENTS {
            sink.push(PlatformEvent::FullRefreshRequested {
                epoch: epoch as u64,
            });
        }
        sink.push(PlatformEvent::HotkeyRepeat {
            binding_id: 1,
            mode: "main".to_owned(),
            registration: None,
            at: SimInstant(2),
            permit: aero_platform::backend::RepeatPermit::default(),
        });
        let guard = sink
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let FifoSinkState::Buffering { events: buf, .. } = &*guard else {
            panic!("unexpected attached state")
        };
        assert!(matches!(
            buf.front(),
            Some((PlatformEvent::SessionLocked { .. }, _))
        ));
        assert_eq!(buf.len(), MAX_FIFO_OVERFLOW_EVENTS);
    }

    #[tokio::test]
    async fn shutdown_survives_unconsumed_stop_and_late_subscription() {
        let (tx, mut rx) = mpsc::channel::<ActorMsg>(1);
        let (shutdown_tx, first) = watch::channel(false);
        let handle = DaemonHandle {
            #[cfg(target_os = "linux")]
            kwin_debug: None,
            tx,
            lock_epoch: Arc::default(),
            next_request_id: Arc::new(AtomicU64::new(1)),
            hub: SubscriberHub::new(),
            shutdown_tx,
        };
        // SelectionClear may end the actor after the stop marker is queued
        // but before it can consume or acknowledge that marker.
        let mut stop = std::pin::pin!(handle.stop_actor_without_restore());
        tokio::select! {
            biased;
            () = &mut stop => panic!("returned while receiver still open"),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(rx.len(), 1);
        rx.close();
        tokio::select! {
            biased;
            () = &mut stop => {}
            () = tokio::task::yield_now() => panic!("hung on abandoned stop marker"),
        }
        drop(first);
        handle.request_shutdown();
        assert!(*handle.subscribe_shutdown().borrow());
    }

    #[tokio::test]
    async fn fifo_sink_preserves_strict_causal_order_when_inbox_is_full() {
        // Construct a tiny 1-slot inbox so backpressure triggers deterministically (`H2`, `M8`).
        let (tx, mut rx) = mpsc::channel::<ActorMsg>(1);
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let handle = DaemonHandle {
            #[cfg(target_os = "linux")]
            kwin_debug: None,
            tx,
            lock_epoch: Arc::default(),
            next_request_id: Arc::new(AtomicU64::new(1)),
            hub: SubscriberHub::new(),
            shutdown_tx,
        };
        let sink = FifoPlatformEventSink::new();
        sink.attach(handle, tokio::runtime::Handle::current(), Arc::new(|| {}))
            .await;

        // Fill slot 1 synchronously via `try_send`, then push 10 more causal events + noise.
        for seq in 1u64..=10 {
            sink.push(PlatformEvent::WindowDestroyed {
                handle: PlatformWindowHandle(seq),
                at: SimInstant(seq),
            });
            sink.push(PlatformEvent::PointerMoved {
                point: Point::new(i32::try_from(seq).unwrap_or(0), 0),
                hit: aero_platform::PointerHit::Unknown,
                at: SimInstant(seq),
            });
        }

        let mut received_handles = Vec::new();
        while received_handles.len() < 10 {
            let Some(msg) = rx.recv().await else {
                break;
            };
            if let ActorMsg::PlatformEvent(PlatformEvent::WindowDestroyed { handle, .. }, _) = msg {
                received_handles.push(handle.0);
            }
        }
        assert_eq!(received_handles, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    }
}
