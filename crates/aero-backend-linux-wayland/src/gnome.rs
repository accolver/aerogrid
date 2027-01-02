//! Linux GNOME Shell 46-51 Wayland [`PlatformBackend`] (`TDD.md §8.3`, `R2-C1`, `R2-C2`, `R2-C5`).
//!
//! - Binds `aerogrid-gnome.sock` via `aero_backend_linux_common::fs_sec::linux` (`0700` dir, `0600`
//!   socket, `O_NOFOLLOW`) strictly AFTER `IpcServer::bind` holds `s.lock` (never touches `s.lock`).
//! - Authenticates every connecting bridge via `UnixStream::peer_cred()` + fresh
//!   `org.freedesktop.DBus.GetConnectionUnixProcessID("org.gnome.Shell")` (zero `/proc/<pid>/exe`).
//! - Never emits `WindowDestroyed` on bridge EOF (`R2-C1`); on `Hello`, emits
//!   `PlatformEvent::BridgeReconnected` and replays cached bindings, tray state, and runtime config.
//! - Supports `--recover-only` via direct `org.gnome.Shell` `/org/aerogrid/GnomeBridge`
//!   `RecoverWindows() -> u32` (`R2-C5`).

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Notify, mpsc as tokio_mpsc};
use tokio::task::JoinHandle;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::{Connection, Proxy};

use aero_backend_linux_common::LinuxAuxWorker;
use aero_backend_linux_common::fs_sec::linux::{
    chmod_0600_in_dir, prepare_private_socket_path, unlink_in_dir,
};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, NativeWindowStateOp,
    PlatformBackend, PlatformError, PlatformEvent, PlatformWindowHandle, Point, PointerHit,
    RecoveryEntry, RestoreSummary, RpcPayload, RuntimeBackendConfig, SimInstant, TrayMenuState,
    VolumeOp, WindowHideOp, WindowShowMoveOp, backend::OneShotPermit,
};

use crate::WaylandError;
use crate::detect::GNOME_SHELL_BUS_NAME;
use crate::gnome_capabilities;
use crate::keymap::{encode_gnome_binding, mode_needs_modal_grab};
use crate::lock_watcher::{LockStateEmitter, spawn_lock_watchers};
use crate::protocol::{
    DaemonToGnomeBridge, GnomeBridgeToDaemon, GnomeFocusWire, GnomeHideWire, GnomeShowMoveWire,
    MAX_BRIDGE_FRAME_BYTES, parse_gnome_line, parse_wire_tray_action,
};
use crate::reconciler::{
    ASYNC_CONFIGURE_SETTLE_US, AsyncConfigureTracker, BridgeReconnectCache,
    classify_gnome_wire_window,
};

/// Default filename for the GNOME Shell bridge UDS inside the private `0700` state directory.
pub const GNOME_BRIDGE_SOCKET_FILENAME: &str = "aerogrid-gnome.sock";
/// D-Bus object path exported by `bridges/gnome-shell/extension.js` on GNOME Shell's own bus.
pub const GNOME_RECOVERY_DBUS_PATH: &str = "/org/aerogrid/GnomeBridge";
/// D-Bus interface exported by `bridges/gnome-shell/extension.js`.
pub const GNOME_RECOVERY_DBUS_IFACE: &str = "org.aerogrid.GnomeBridge";
/// Bounded outbound command queue to the connected GNOME extension (`AGENTS.md §5.2`).
const MAX_OUTBOUND_BRIDGE_MSGS: usize = 256;

mod probes;
use probes::{GoneProbes, PROBE_TOKEN_BASE};

/// Event delivery callback invoked by [`GnomeBackend`].
pub type WaylandEventSink = Arc<dyn Fn(PlatformEvent) + Send + Sync>;

/// Startup configuration for [`GnomeBackend`].
#[derive(Debug, Clone)]
pub struct GnomeBackendConfig {
    /// Verified private `0700` state directory (typically `$XDG_RUNTIME_DIR/aerogrid`).
    pub state_dir: PathBuf,
    /// Socket filename inside `state_dir` (default: `"aerogrid-gnome.sock"`).
    pub socket_filename: String,
    /// D-Bus well-known name whose PID must match `peer_cred().pid()` (default `"org.gnome.Shell"`).
    pub expected_shell_bus_name: String,
    /// Session bus for disposable recovery calls. Private buses must supply their own address.
    pub recovery_bus_address: Option<zbus::Address>,
    /// Subscribe to system-bus `login1` in addition to session `ScreenSaver` (false in unit tests).
    pub include_system_lock_bus: bool,
    pub initial_keymap: CompiledKeymap,
    pub use_physical_preset: bool,
    pub read_only: bool,
    pub clock_origin: Option<Instant>,
}

impl GnomeBackendConfig {
    #[must_use]
    pub fn new(state_dir: PathBuf, initial_keymap: CompiledKeymap) -> Self {
        Self {
            state_dir,
            socket_filename: GNOME_BRIDGE_SOCKET_FILENAME.to_owned(),
            expected_shell_bus_name: GNOME_SHELL_BUS_NAME.to_owned(),
            recovery_bus_address: zbus::Address::session().ok(),
            include_system_lock_bus: true,
            initial_keymap,
            use_physical_preset: false,
            read_only: false,
            clock_origin: None,
        }
    }
}

/// RAII guard owning the private directory FD and unlinking ONLY `aerogrid-gnome.sock` on drop
/// (`R2-C2` — never locks or unlinks `s.lock`!).
struct BridgeSocketGuard {
    dir_fd: OwnedFd,
    filename: String,
    path: PathBuf,
}

impl Drop for BridgeSocketGuard {
    fn drop(&mut self) {
        let _ = unlink_in_dir(&self.dir_fd, &self.filename);
    }
}

// Keep keymap expansion off the sender lock and Brain. The writer expands
// exactly the map and preset admitted together in one bounded queue slot.
enum Outbound {
    Wire(DaemonToGnomeBridge),
    Bindings {
        token: u64,
        mode: String,
        keymap: Arc<CompiledKeymap>,
        use_physical: bool,
    },
}

#[derive(Clone)]
struct GnomeSender(tokio_mpsc::Sender<Outbound>);

struct GnomePermit(tokio_mpsc::OwnedPermit<Outbound>);

impl GnomePermit {
    fn send(self, msg: DaemonToGnomeBridge) {
        self.0.send(Outbound::Wire(msg));
    }
}

impl GnomeSender {
    fn try_reserve_owned(self) -> Result<GnomePermit, ()> {
        self.0.try_reserve_owned().map(GnomePermit).map_err(|_| ())
    }

    fn try_send(&self, msg: DaemonToGnomeBridge) -> Result<(), ()> {
        self.0.try_send(Outbound::Wire(msg)).map_err(|_| ())
    }
}

#[derive(Default)]
struct BindingReplay {
    next_token: u64,
    pending: Option<(u64, String)>,
    rollback: Option<OneShotPermit>,
    deferred: bool,
}

impl BindingReplay {
    fn revoke(&mut self) {
        if let Some(permit) = self.rollback.take() {
            permit.cancel();
        }
    }

    fn consume(&mut self, token: u64, mode: &str, ok: bool) -> Option<OneShotPermit> {
        self.pending
            .take_if(|(id, expected)| *id == token && expected == mode)?;
        if ok || mode == "main" {
            return None;
        }
        let permit = OneShotPermit::default();
        self.rollback = Some(permit.clone());
        Some(permit)
    }
}

#[derive(PartialEq, Eq)]
enum PendingRpc {
    Bindings(String),
    Close,
    Titles,
    DebugInfo,
    Pointer,
    NativeWindowState,
}

struct ForegroundBindings {
    token: CommandToken,
    mode: String,
    keymap: Arc<CompiledKeymap>,
    admitted: bool,
}

#[derive(Default)]
struct GnomeSharedState {
    read_only: bool,
    ready: bool,
    outbound: Option<(u64, GnomeSender)>,
    cache: BridgeReconnectCache,
    binding_replay: BindingReplay,
    foreground: Option<ForegroundBindings>,
    pending_rpcs: BTreeMap<u64, PendingRpc>,
    last_pointer_query: Option<u64>,
    pending_restore: BTreeMap<u64, std_mpsc::SyncSender<RestoreSummary>>,
    configure_tracker: AsyncConfigureTracker,
    xwayland_handles: BTreeSet<PlatformWindowHandle>,
    max_scale_ceil: i32,
}

impl GnomeSharedState {
    fn enqueue_bindings(&mut self, token: u64, mode: &str, keymap: &Arc<CompiledKeymap>) -> bool {
        let Some((_, tx)) = &self.outbound else {
            return false;
        };
        let Ok(slot) = tx.0.try_reserve() else {
            return false;
        };
        // The writer can run concurrently: revoke after successful reservation
        // but before the newer binding frame becomes visible.
        self.binding_replay.revoke();
        self.binding_replay.deferred = false;
        slot.send(Outbound::Bindings {
            token,
            mode: mode.to_owned(),
            keymap: Arc::clone(keymap),
            use_physical: self.cache.runtime_config.use_physical_preset,
        });
        true
    }

    fn replay(&mut self) {
        let Some((_, tx)) = &self.outbound else {
            return;
        };
        let cfg = self.cache.runtime_config;
        let _ = tx.try_send(DaemonToGnomeBridge::UpdateRuntimeConfig {
            wm_active: cfg.wm_active,
            focus_follows_mouse: cfg.focus_follows_mouse,
        });
        if let Some(state) = &self.cache.tray_state {
            let _ = tx.try_send(DaemonToGnomeBridge::UpdateTrayState {
                state: Box::new(state.clone()),
            });
        }
        self.replay_bindings();
    }

    fn replay_bindings(&mut self) {
        let Some((mode, keymap)) = self.cache.active_bindings.clone() else {
            return;
        };
        // Keep legacy token zero for the first replay. Repeated reconnects
        // need distinct JS-exact tokens even when the mode hasn't changed.
        // Title probes have a separate reply variant in this reserved range.
        let token = self.binding_replay.next_token;
        if token < 2 * PROBE_TOKEN_BASE && self.enqueue_bindings(token, &mode, &keymap) {
            self.foreground = None;
            self.binding_replay.pending = Some((token, mode));
            self.binding_replay.next_token = (token + 1).max(PROBE_TOKEN_BASE);
        }
    }

    fn tolerance_for(&self, handle: PlatformWindowHandle) -> i32 {
        let base = 2i32;
        if self.xwayland_handles.contains(&handle) {
            base.saturating_add(self.max_scale_ceil.max(1))
        } else {
            base
        }
    }
}

#[derive(Clone)]
struct RecoveryBus {
    path: PathBuf,
    guid: zbus::OwnedGuid,
}

impl RecoveryBus {
    fn new(address: &zbus::Address, conn: &Connection) -> Option<Self> {
        Some(Self {
            path: crate::unix_bus_path(address)?,
            guid: conn.server_guid().clone(),
        })
    }

    async fn recover(self, bus: &str, deadline: Instant) -> Option<u32> {
        // zbus's address builder uses a blocking connect that can survive
        // cancellation when the listener backlog is full. Supply a Tokio stream.
        let stream = UnixStream::connect(self.path).await.ok()?.into_std().ok()?;
        let conn = zbus::connection::Builder::unix_stream(stream)
            .build()
            .await
            .ok()?;
        if conn.server_guid() != &self.guid || Instant::now() >= deadline {
            return None;
        }
        // A legacy count cannot certify shutdown: D-Bus can overtake hides
        // buffered in either process or the socket, even after writer abort.
        let reply = conn
            .call_method(
                Some(bus),
                GNOME_RECOVERY_DBUS_PATH,
                Some(GNOME_RECOVERY_DBUS_IFACE),
                "FenceAndRecoverWindows",
                &(std::process::id(),),
            )
            .await
            .ok()?;
        reply.body().deserialize().ok()
    }
}

/// Live GNOME Shell 46-51 Wayland [`PlatformBackend`].
pub struct GnomeBackend {
    socket_guard: BridgeSocketGuard,
    recovery_bus: Option<RecoveryBus>,
    shutting_down: tokio::sync::watch::Sender<bool>,
    expected_shell_bus_name: String,
    shared: Arc<Mutex<GnomeSharedState>>,
    configure_notify: Arc<Notify>,
    conn_epoch: Arc<AtomicU64>,
    next_internal_token: AtomicU64,
    event_sink: WaylandEventSink,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
    aux_worker: LinuxAuxWorker,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    runtime: TokioHandle,
}

impl std::fmt::Debug for GnomeBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GnomeBackend")
            .field("socket_path", &self.socket_guard.path)
            .field("conn_epoch", &self.conn_epoch.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl GnomeBackend {
    /// Binds `aerogrid-gnome.sock` (`0700`/`0600`, `O_NOFOLLOW`), spawns the accept loop and lock
    /// watchers on the active Tokio runtime, and returns the ready [`GnomeBackend`].
    pub fn start(
        cfg: GnomeBackendConfig,
        dbus_conn: Connection,
        event_sink: WaylandEventSink,
    ) -> Result<Arc<Self>, WaylandError> {
        let (dir_fd, sock_path) =
            prepare_private_socket_path(&cfg.state_dir, &cfg.socket_filename)?;
        let listener = UnixListener::bind(&sock_path)?;
        chmod_0600_in_dir(&dir_fd, &cfg.socket_filename)?;

        let socket_guard = BridgeSocketGuard {
            dir_fd,
            filename: cfg.socket_filename.clone(),
            path: sock_path,
        };

        let started_at = cfg.clock_origin.unwrap_or_else(Instant::now);
        let clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync> = Arc::new(move || {
            let us = u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
            SimInstant(us)
        });
        let aux_worker = LinuxAuxWorker::spawn(Arc::clone(&event_sink), Arc::clone(&clock_now));

        let mut initial_cache = BridgeReconnectCache {
            runtime_config: RuntimeBackendConfig {
                automatically_unhide_macos_hidden_apps: false,
                focus_follows_mouse: false,
                use_physical_preset: cfg.use_physical_preset,
                wm_active: !cfg.read_only,
                kde_modal_overlay: false,
            },
            ..BridgeReconnectCache::default()
        };
        if !cfg.read_only && !cfg.initial_keymap.mode.is_empty() {
            initial_cache.active_bindings = Some((
                cfg.initial_keymap.mode.clone(),
                Arc::new(cfg.initial_keymap),
            ));
        }

        let shared = Arc::new(Mutex::new(GnomeSharedState {
            read_only: cfg.read_only,
            cache: initial_cache,
            configure_tracker: AsyncConfigureTracker::new(),
            max_scale_ceil: 1,
            ..GnomeSharedState::default()
        }));
        let configure_notify = Arc::new(Notify::new());
        let conn_epoch = Arc::new(AtomicU64::new(0));
        let runtime = TokioHandle::current();

        // Mark `refresh_pending` on `SessionUnlocked` if extension is still reconnecting (`R2-C1`).
        let shared_for_unlock = Arc::clone(&shared);
        let unlock_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let mut g = match shared_for_unlock.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            if g.outbound.is_none() {
                g.cache.refresh_pending = true;
            }
        });
        let lock_emitter = LockStateEmitter::new(
            Arc::clone(&event_sink),
            Arc::clone(&clock_now),
            Some(unlock_hook),
        );
        let mut tasks =
            spawn_lock_watchers(dbus_conn.clone(), lock_emitter, cfg.include_system_lock_bus);

        // Zero-idle-CPU `Notify`-driven 250 ms `AsyncConfigureTracker` settle reaper (`R1-C3`).
        tasks.push(spawn_gnome_configure_reaper(
            Arc::clone(&shared),
            Arc::clone(&configure_notify),
            Arc::clone(&event_sink),
            Arc::clone(&clock_now),
        ));

        let recovery_bus = cfg
            .recovery_bus_address
            .as_ref()
            .and_then(|addr| RecoveryBus::new(addr, &dbus_conn));
        tasks.push(tokio::spawn(run_gnome_accept_loop(
            listener,
            dbus_conn,
            cfg.expected_shell_bus_name.clone(),
            Arc::clone(&shared),
            Arc::clone(&conn_epoch),
            Arc::clone(&event_sink),
            Arc::clone(&clock_now),
        )));

        Ok(Arc::new(Self {
            socket_guard,
            recovery_bus,
            shutting_down: tokio::sync::watch::Sender::new(false),
            expected_shell_bus_name: cfg.expected_shell_bus_name,
            shared,
            configure_notify,
            conn_epoch,
            next_internal_token: AtomicU64::new(1_000_000),
            event_sink,
            clock_now,
            aux_worker,
            tasks: Mutex::new(tasks),
            runtime,
        }))
    }

    #[must_use]
    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_guard.path
    }

    /// Stops background tasks and auxiliary worker cleanly.
    pub fn shutdown(&self) {
        self.shutting_down.send_replace(true);
        if let Ok(mut tasks) = self.tasks.lock() {
            for t in tasks.drain(..) {
                t.abort();
            }
        }
        self.aux_worker.stop();
    }

    fn send_to_bridge(&self, msg: DaemonToGnomeBridge) -> bool {
        let tx = {
            let g = match self.shared.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            g.outbound.as_ref().map(|(_, tx)| tx.clone())
        };
        tx.is_some_and(|sender| sender.try_send(msg).is_ok())
    }

    fn submit_bindings(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
        foreground: bool,
    ) {
        if token.0 == 0 || token.0 >= PROBE_TOKEN_BASE {
            self.fail_rpc_disconnected(token);
            return;
        }
        let connected = {
            let mut g = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let admitted = g.enqueue_bindings(token.0, mode, &keymap);
            if !foreground {
                g.foreground = None;
                g.cache.active_bindings = Some((mode.to_owned(), keymap));
                // Urgent exit and disable are already committed in Brain.
                // Coalesce correction without reviving the failed RPC.
                g.binding_replay.deferred =
                    !admitted && g.outbound.is_some() && matches!(mode, "main" | "");
            } else if admitted || g.outbound.is_none() {
                g.foreground = Some(ForegroundBindings {
                    token,
                    mode: mode.to_owned(),
                    keymap,
                    admitted,
                });
            }
            if admitted {
                g.binding_replay.pending = None;
                g.pending_rpcs
                    .insert(token.0, PendingRpc::Bindings(mode.to_owned()));
                return;
            }
            g.outbound.is_some()
        };
        if connected {
            self.fail_rpc_disconnected(token);
        } else {
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Ok(RpcPayload::BindingsApplied {
                    mode: mode.to_owned(),
                    warnings: vec![
                        "GNOME Shell bridge not connected yet; keymap cached for reconnect"
                            .to_owned(),
                    ],
                }),
                at: (self.clock_now)(),
            });
        }
    }

    fn submit_pointer_query(&self, epoch: u64, token: CommandToken, serialized: bool) -> bool {
        let Ok(mut g) = self.shared.lock() else {
            return false;
        };
        let Some((_, tx)) = g
            .outbound
            .as_ref()
            .filter(|(current, _)| g.ready && *current == epoch)
        else {
            return false;
        };
        if g.pending_rpcs.contains_key(&token.0) {
            return false;
        }
        let Ok(permit) = tx.clone().try_reserve_owned() else {
            return false;
        };
        // The Brain serializes lazy moves. An older unanswered query timed
        // out; retire it even if this stream stays connected indefinitely.
        if serialized
            && let Some(old) = g.last_pointer_query.replace(token.0)
            && g.pending_rpcs.get(&old) == Some(&PendingRpc::Pointer)
        {
            g.pending_rpcs.remove(&old);
        }
        g.pending_rpcs.insert(token.0, PendingRpc::Pointer);
        permit.send(DaemonToGnomeBridge::QueryPointer { token: token.0 });
        true
    }

    fn fail_rpc_disconnected(&self, token: CommandToken) {
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: Err(PlatformError::BridgeDisconnected),
            at: (self.clock_now)(),
        });
    }
}

impl Drop for GnomeBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl PlatformBackend for GnomeBackend {
    fn capabilities(&self) -> BackendCapabilities {
        gnome_capabilities()
    }

    fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<WindowShowMoveOp>) {
        self.dispatch_gnome_show(
            self.conn_epoch.load(Ordering::Acquire),
            plan_id,
            ops,
            false,
            &|| true,
        );
    }

    fn dispatch_gnome_show(
        &self,
        epoch: u64,
        _plan_id: u64,
        ops: Vec<WindowShowMoveOp>,
        restore_only: bool,
        admit: &dyn Fn() -> bool,
    ) -> bool {
        let now = (self.clock_now)();
        let mut armed_any = false;
        let Ok(mut g) = self.shared.lock() else {
            return false;
        };
        let Some((_, tx)) = g
            .outbound
            .as_ref()
            .filter(|(current, _)| g.ready && *current == epoch)
        else {
            return false;
        };
        let Ok(permit) = tx.clone().try_reserve_owned() else {
            return false;
        };
        let wire_ops = ops
            .iter()
            .map(|op| GnomeShowMoveWire {
                window_id: op.handle.0,
                tx_gen: op.tx_gen,
                unhide: op.unhide,
                target_rect: op.target_rect,
                is_floating: op.is_floating,
                is_native_fullscreen: op.is_native_fullscreen,
            })
            .collect();
        if !admit() {
            return false;
        }
        permit.send(DaemonToGnomeBridge::ShowAndMove { ops: wire_ops });
        for op in ops {
            if !restore_only && !op.is_native_fullscreen {
                g.configure_tracker
                    .arm(op.handle, op.tx_gen, op.target_rect, None, now);
                armed_any = true;
            }
        }
        drop(g);
        if armed_any {
            self.configure_notify.notify_one();
        }
        true
    }

    fn dispatch_hide_and_focus(
        &self,
        plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    ) {
        self.dispatch_gnome_hide(
            self.conn_epoch.load(Ordering::Acquire),
            plan_id,
            hides,
            focus,
            &|| true,
        );
    }

    fn dispatch_gnome_hide(
        &self,
        epoch: u64,
        _plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
        admit: &dyn Fn() -> bool,
    ) -> bool {
        let Ok(mut g) = self.shared.lock() else {
            return false;
        };
        let Some((_, tx)) = g
            .outbound
            .as_ref()
            .filter(|(current, _)| g.ready && *current == epoch)
        else {
            return false;
        };
        let Ok(permit) = tx.clone().try_reserve_owned() else {
            return false;
        };
        let wire_hides: Vec<GnomeHideWire> = hides
            .iter()
            .map(|h| GnomeHideWire {
                window_id: h.handle.0,
                tx_gen: h.tx_gen,
            })
            .collect();
        let wire_focus = focus.map(|f| GnomeFocusWire {
            window_id: f.target.map(|h| h.0),
            focus_gen: f.focus_gen,
            raise: f.raise,
        });
        if !admit() {
            return false;
        }
        permit.send(DaemonToGnomeBridge::HideAndFocus {
            hides: wire_hides,
            focus: wire_focus,
        });
        for h in hides {
            g.configure_tracker.remove(h.handle);
        }
        true
    }

    fn dispatch_warp_pointer(&self, plan_id: u64, point: Point) {
        self.dispatch_gnome_warp(
            self.conn_epoch.load(Ordering::Acquire),
            plan_id,
            point,
            &|| true,
        );
    }

    fn dispatch_gnome_warp(
        &self,
        epoch: u64,
        _plan_id: u64,
        point: Point,
        admit: &dyn Fn() -> bool,
    ) -> bool {
        let Ok(g) = self.shared.lock() else {
            return false;
        };
        let Some((_, tx)) = g
            .outbound
            .as_ref()
            .filter(|(current, _)| g.ready && *current == epoch)
        else {
            return false;
        };
        let Ok(permit) = tx.clone().try_reserve_owned() else {
            return false;
        };
        if !admit() {
            return false;
        }
        permit.send(DaemonToGnomeBridge::WarpPointer { point });
        true
    }

    fn set_active_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
    ) {
        self.submit_bindings(token, mode, keymap, false);
    }

    fn set_foreground_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
    ) {
        self.submit_bindings(token, mode, keymap, true);
    }

    fn finish_foreground_bindings(&self, token: CommandToken, commit: bool) -> bool {
        let mut g = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Timeout/cancellation can win even with a reply already queued.
        g.pending_rpcs.remove(&token.0);
        let Some(candidate) = g.foreground.take_if(|f| f.token == token) else {
            return false;
        };
        if commit {
            g.cache.active_bindings = Some((candidate.mode, candidate.keymap));
        } else if candidate.admitted {
            // Shell drops the prior grabs before attempting the new map.
            g.binding_replay.deferred = g.cache.active_bindings.is_some();
            g.replay_bindings();
        }
        true
    }

    fn request_full_refresh(&self, epoch: u64) {
        if !self.send_to_bridge(DaemonToGnomeBridge::RequestFullRefresh { epoch })
            && let Ok(mut g) = self.shared.lock()
        {
            g.cache.refresh_pending = true;
        }
    }

    fn close_window_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        _quit_if_last: bool,
    ) {
        let sent = {
            let mut g = match self.shared.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            if let Some((_, tx)) = &g.outbound {
                if tx
                    .try_send(DaemonToGnomeBridge::CloseWindow {
                        token: token.0,
                        window_id: handle.0,
                    })
                    .is_ok()
                {
                    g.pending_rpcs.insert(token.0, PendingRpc::Close);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !sent {
            self.fail_rpc_disconnected(token);
        }
    }

    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>) {
        if token.0 >= PROBE_TOKEN_BASE {
            self.fail_rpc_disconnected(token);
            return;
        }
        let ids: Vec<u64> = handles.into_iter().map(|h| h.0).collect();
        let sent = {
            let mut g = match self.shared.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            if let Some((_, tx)) = &g.outbound {
                if tx
                    .try_send(DaemonToGnomeBridge::FetchTitles {
                        token: token.0,
                        window_ids: ids,
                    })
                    .is_ok()
                {
                    g.pending_rpcs.insert(token.0, PendingRpc::Titles);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !sent {
            self.fail_rpc_disconnected(token);
        }
    }

    fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle) {
        let sent = {
            let mut g = match self.shared.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            if let Some((_, tx)) = &g.outbound {
                if tx
                    .try_send(DaemonToGnomeBridge::DumpDebugInfo {
                        token: token.0,
                        window_id: handle.0,
                    })
                    .is_ok()
                {
                    g.pending_rpcs.insert(token.0, PendingRpc::DebugInfo);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !sent {
            self.fail_rpc_disconnected(token);
        }
    }

    fn query_pointer_position_async(&self, token: CommandToken) {
        if !self.submit_pointer_query(self.conn_epoch.load(Ordering::Acquire), token, false) {
            self.fail_rpc_disconnected(token);
        }
    }

    fn query_gnome_pointer(&self, epoch: u64, token: CommandToken) -> bool {
        self.submit_pointer_query(epoch, token, true)
    }

    fn adjust_volume_async(&self, token: CommandToken, op: VolumeOp) {
        self.aux_worker.enqueue_volume(token, op);
    }

    fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
        self.aux_worker.enqueue_set_login_item(token, enabled);
    }

    fn set_native_window_state_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) {
        let (op_str, fullscreen) = match op {
            NativeWindowStateOp::SetFullscreen(fs) => ("fullscreen".to_owned(), fs),
            NativeWindowStateOp::Minimize => ("minimize".to_owned(), None),
        };
        let sent = {
            let mut g = match self.shared.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            if let Some((_, tx)) = &g.outbound {
                if tx
                    .try_send(DaemonToGnomeBridge::SetNativeWindowState {
                        token: token.0,
                        window_id: handle.0,
                        op: op_str,
                        fullscreen,
                    })
                    .is_ok()
                {
                    g.pending_rpcs
                        .insert(token.0, PendingRpc::NativeWindowState);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !sent {
            self.fail_rpc_disconnected(token);
        }
    }

    fn on_runtime_config_changed(&self, cfg: RuntimeBackendConfig) {
        let mut g = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.cache.runtime_config = cfg;
        // Authentication installs the sender before Hello. Until Hello replays
        // both snapshots under this lock, coalesce startup changes in the cache.
        if g.ready
            && let Some((_, sender)) = &g.outbound
        {
            let _ = sender.try_send(DaemonToGnomeBridge::UpdateRuntimeConfig {
                wm_active: cfg.wm_active,
                focus_follows_mouse: cfg.focus_follows_mouse,
            });
        }
    }

    fn update_tray_state(&self, state: TrayMenuState) {
        let mut g = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.cache.tray_state = Some(state.clone());
        if g.ready
            && let Some((_, sender)) = &g.outbound
        {
            let _ = sender.try_send(DaemonToGnomeBridge::UpdateTrayState {
                state: Box::new(state),
            });
        }
    }

    fn activate_settings_window(&self, pid: u32, handle: Option<PlatformWindowHandle>) {
        if pid == 0 {
            return;
        }
        let _ = self.send_to_bridge(DaemonToGnomeBridge::ActivateWindow {
            window_id: handle.map(|h| h.0),
            pid,
        });
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        timeout: Duration,
    ) -> RestoreSummary {
        // Share ONE cumulative deadline across UDS + D-Bus fallback and clean up `pending_restore`
        // on timeout (`R1-L1`).
        // The shell may own hides absent from the coordinator snapshot.
        let unconfirmed = RestoreSummary {
            restored: 0,
            failed: entries.len().max(1),
        };
        if *self.shutting_down.borrow() {
            return unconfirmed;
        }
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return unconfirmed;
        };
        let tok = self.next_internal_token.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        let sent = {
            let mut g = match self.shared.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            // The actor has stopped. A replacement Hello during terminal
            // restoration must not re-enable pinning or grab shortcuts.
            g.cache.runtime_config.wm_active = false;
            g.cache.tray_state = None;
            g.cache.active_bindings = None;
            g.foreground = None;
            g.binding_replay.revoke();
            g.binding_replay.deferred = false;
            if let Some((_, tx)) = &g.outbound {
                if tx
                    .try_send(DaemonToGnomeBridge::RestoreAll { token: tok })
                    .is_ok()
                {
                    g.pending_restore.insert(tok, reply_tx);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if sent {
            // Give UDS half the budget so D-Bus fallback still has budget if UDS is hung.
            let uds_budget = timeout
                .checked_div(2)
                .unwrap_or(timeout)
                .max(Duration::from_millis(200))
                .min(deadline.saturating_duration_since(Instant::now()));
            if let Ok(summary) = reply_rx.recv_timeout(uds_budget) {
                if Instant::now() >= deadline || *self.shutting_down.borrow() {
                    return unconfirmed;
                }
                return summary;
            }
            if let Ok(mut g) = self.shared.lock() {
                let _ = g.pending_restore.remove(&tok);
            }
        }
        let Some(recovery_bus) = self.recovery_bus.clone() else {
            return unconfirmed;
        };
        if Instant::now() >= deadline || *self.shutting_down.borrow() {
            return unconfirmed;
        }
        // Cancellation can interrupt a partial write. Never share this connection
        // with the bridge authenticator or lock watcher.
        let bus = self.expected_shell_bus_name.clone();
        let mut shutdown = self.shutting_down.subscribe();
        let (fb_tx, fb_rx) = std_mpsc::sync_channel(1);
        let task = self.runtime.spawn(async move {
            if Instant::now() >= deadline {
                return;
            }
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stopped| *stopped) => {}
                () = tokio::time::sleep_until(deadline.into()) => {}
                result = recovery_bus.recover(&bus, deadline) => { let _ = fb_tx.send(result); }
            }
        });
        let result = fb_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        task.abort();
        match result {
            Ok(Some(restored)) if Instant::now() < deadline && !*self.shutting_down.borrow() => {
                RestoreSummary {
                    restored: usize::try_from(restored).unwrap_or(usize::MAX),
                    failed: 0,
                }
            }
            _ => unconfirmed,
        }
    }
}

/// Calls `org.aerogrid.GnomeBridge.RecoverWindows() -> u32` exported directly on GNOME Shell's
/// own Session D-Bus connection (`R2-C5`, `R1-H5`).
pub async fn recover_gnome_via_dbus(conn: &Connection, bus_name: &str) -> Result<u32, String> {
    let proxy = Proxy::new(
        conn,
        bus_name,
        GNOME_RECOVERY_DBUS_PATH,
        GNOME_RECOVERY_DBUS_IFACE,
    )
    .await
    .map_err(|err| format!("failed creating GNOME recovery proxy on '{bus_name}': {err}"))?;
    let restored: u32 = proxy
        .call("RecoverWindows", &())
        .await
        .map_err(|err| format!("GNOME RecoverWindows D-Bus call failed: {err}"))?;
    Ok(restored)
}

fn build_gnome_set_bindings_msg(
    token: u64,
    mode: &str,
    keymap: &CompiledKeymap,
    use_physical: bool,
) -> DaemonToGnomeBridge {
    let use_modal_grab = mode_needs_modal_grab(mode, &keymap.bindings);
    let bindings = keymap
        .bindings
        .iter()
        .filter_map(|b| encode_gnome_binding(b, use_physical))
        .collect();
    DaemonToGnomeBridge::SetBindings {
        token,
        mode: mode.to_owned(),
        use_modal_grab,
        bindings,
    }
}

async fn verify_gnome_peer(
    stream: &UnixStream,
    dbus_conn: &Connection,
    expected_shell_bus_name: &str,
) -> Result<u32, String> {
    let cred = stream
        .peer_cred()
        .map_err(|err| format!("peer_cred failed: {err}"))?;
    let my_uid = rustix::process::geteuid().as_raw();
    if cred.uid() != my_uid {
        return Err(format!(
            "rejected GNOME bridge peer uid {} != {my_uid}",
            cred.uid()
        ));
    }
    let peer_pid = cred
        .pid()
        .and_then(|p| u32::try_from(p).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| "missing or invalid peer PID on GNOME bridge socket".to_owned())?;
    // In production (`org.gnome.Shell`), reject self-connections (`TDD.md §8.3`, `R1-M3`).
    if expected_shell_bus_name == GNOME_SHELL_BUS_NAME && peer_pid == std::process::id() {
        return Err("rejected self-PID connection to GNOME bridge socket".to_owned());
    }

    // Fresh D-Bus lookup on EVERY connect (never cached at startup, zero `/proc/<pid>/exe`, `R2-C2`!).
    let dbus = DBusProxy::new(dbus_conn)
        .await
        .map_err(|err| format!("DBusProxy failed: {err}"))?;
    let bus_name = BusName::try_from(expected_shell_bus_name)
        .map_err(|err| format!("invalid bus name '{expected_shell_bus_name}': {err}"))?;
    let shell_pid = dbus
        .get_connection_unix_process_id(bus_name)
        .await
        .map_err(|err| {
            format!("GetConnectionUnixProcessID('{expected_shell_bus_name}') failed: {err}")
        })?;
    if peer_pid != shell_pid {
        return Err(format!(
            "rejected GNOME bridge peer pid {peer_pid} != {expected_shell_bus_name} pid {shell_pid}"
        ));
    }
    Ok(peer_pid)
}

async fn accept_gnome_peer(listener: &UnixListener) -> Option<UnixStream> {
    use rustix::io::Errno;
    let mut delay = Duration::from_millis(25);
    loop {
        match listener.accept().await {
            Ok((stream, _)) => return Some(stream),
            Err(err) => {
                if matches!(
                    Errno::from_io_error(&err),
                    Some(Errno::BADF | Errno::INVAL | Errno::NOTSOCK | Errno::OPNOTSUPP)
                ) {
                    eprintln!("ERROR: GNOME bridge listener unusable: {err}");
                    return None;
                }
                // EMFILE can leave the listener continuously readable. Yield even
                // on repeated errors, logging only once per failure episode.
                if delay == Duration::from_millis(25) {
                    eprintln!("WARN: GNOME bridge accept failed, retrying: {err}");
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(500));
            }
        }
    }
}

async fn run_gnome_accept_loop(
    listener: UnixListener,
    dbus_conn: Connection,
    expected_shell_bus_name: String,
    shared: Arc<Mutex<GnomeSharedState>>,
    conn_epoch: Arc<AtomicU64>,
    event_sink: WaylandEventSink,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
) {
    // Serialize reader publication (including Hello and EOF) with ownership
    // transfer. Never hold the backend state lock while calling the sink.
    let publication = Arc::new(Mutex::new(None));
    let mut client = tokio::task::JoinSet::new();
    while let Some(stream) = accept_gnome_peer(&listener).await {
        if let Err(reason) = verify_gnome_peer(&stream, &dbus_conn, &expected_shell_bus_name).await
        {
            eprintln!("WARN: GNOME bridge auth rejected connection: {reason}");
            continue;
        }

        // Retire both halves, including any blocked partial write, before
        // publishing a new epoch. Dropping the accept loop also aborts them.
        client.shutdown().await;
        let mut owner = publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (out_tx, out_rx) = tokio_mpsc::channel(MAX_OUTBOUND_BRIDGE_MSGS);
        let epoch = {
            let mut g = match shared.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            let epoch = conn_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            g.ready = false;
            g.outbound = Some((epoch, GnomeSender(out_tx)));
            g.configure_tracker.clear();
            *owner = Some(epoch);
            epoch
        };
        drop(owner);
        // Capture ownership before spawn: even an unpolled task must clean up.
        let lease = GnomeClientLease {
            epoch,
            shared: Arc::clone(&shared),
            publication: Arc::clone(&publication),
            sink: Arc::clone(&event_sink),
            clock: Arc::clone(&clock_now),
        };
        client.spawn(run_gnome_client(stream, out_rx, lease));
    }
    client.shutdown().await;
}

fn spawn_gnome_configure_reaper(
    reaper_shared: Arc<Mutex<GnomeSharedState>>,
    reaper_notify: Arc<Notify>,
    reaper_sink: WaylandEventSink,
    reaper_clock: Arc<dyn Fn() -> SimInstant + Send + Sync>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            reaper_notify.notified().await;
            loop {
                let now = (reaper_clock)();
                let (expired, has_pending) = {
                    let mut g = match reaper_shared.lock() {
                        Ok(guard) => guard,
                        Err(p) => p.into_inner(),
                    };
                    let exp = g.configure_tracker.expire(now);
                    let more = g.configure_tracker.next_deadline_us().is_some();
                    (exp, more)
                };
                for (handle, tx_gen, observed_rect) in expired {
                    (reaper_sink)(PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::Applied {
                            handle,
                            tx_gen,
                            observed_rect,
                        },
                        at: (reaper_clock)(),
                    });
                }
                if !has_pending {
                    break;
                }
                let wait_us = {
                    let g = match reaper_shared.lock() {
                        Ok(guard) => guard,
                        Err(p) => p.into_inner(),
                    };
                    g.configure_tracker
                        .next_deadline_us()
                        .map_or(0, |dl| dl.saturating_sub((reaper_clock)().0))
                        .min(ASYNC_CONFIGURE_SETTLE_US)
                };
                if wait_us > 0 {
                    let _ = tokio::time::timeout(
                        Duration::from_micros(wait_us.max(1_000)),
                        reaper_notify.notified(),
                    )
                    .await;
                }
            }
        }
    })
}

struct GnomeClientLease {
    epoch: u64,
    shared: Arc<Mutex<GnomeSharedState>>,
    publication: Arc<Mutex<Option<u64>>>,
    sink: WaylandEventSink,
    clock: Arc<dyn Fn() -> SimInstant + Send + Sync>,
}

async fn write_gnome_commands(
    mut write_half: tokio::net::unix::OwnedWriteHalf,
    mut out_rx: tokio_mpsc::Receiver<Outbound>,
    probes: &GoneProbes,
    lease: &GnomeClientLease,
) {
    loop {
        let (mut msg, probe) = tokio::select! {
            msg = out_rx.recv() => match msg {
                Some(Outbound::Wire(msg)) => (msg, None),
                Some(Outbound::Bindings { token, mode, keymap, use_physical }) =>
                    (build_gnome_set_bindings_msg(token, &mode, &keymap, use_physical), None),
                None => break,
            },
            (token, id) = probes.next() => (
                DaemonToGnomeBridge::FetchTitles { token, window_ids: vec![id] },
                Some(token),
            ),
        };
        if probe.is_none() {
            // A normal dequeue released capacity. Append at the FIFO tail;
            // if another producer won the slot, the next dequeue tries again.
            let mut g = lease
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.binding_replay.deferred
                && g.outbound
                    .as_ref()
                    .is_some_and(|(epoch, _)| *epoch == lease.epoch)
            {
                g.replay_bindings();
            }
        }
        let Ok(mut json) = serde_json::to_vec(&msg) else {
            break;
        };
        // Drop display labels before live actions, then fall back to counts and flat names.
        if json.len() > MAX_BRIDGE_FRAME_BYTES
            && matches!(msg, DaemonToGnomeBridge::UpdateTrayState { .. })
        {
            for step in 0..3 {
                if let DaemonToGnomeBridge::UpdateTrayState { state } = &mut msg {
                    match step {
                        0 if state.workspace_labels.is_empty() => continue,
                        0 => state.workspace_labels.clear(),
                        1 => {
                            state.workspace_window_ids.clear();
                            state.workspace_window_tokens.clear();
                        }
                        _ => {
                            state.workspace_window_counts.clear();
                            state.config_editor = false;
                        }
                    }
                }
                let Ok(bytes) = serde_json::to_vec(&msg) else {
                    break;
                };
                json = bytes;
                if json.len() <= MAX_BRIDGE_FRAME_BYTES {
                    break;
                }
            }
            if json.len() > MAX_BRIDGE_FRAME_BYTES {
                continue;
            }
        }
        json.push(b'\n');
        if write_half.write_all(&json).await.is_err() {
            break;
        }
        if let Some(token) = probe {
            probes.sent(token);
        }
    }
}

async fn run_gnome_client(
    stream: UnixStream,
    out_rx: tokio_mpsc::Receiver<Outbound>,
    lease: GnomeClientLease,
) {
    let (read_half, write_half) = stream.into_split();
    let mut ready = false;
    let mut reader = BufReader::new(read_half);
    let mut gestures = crate::gesture::Gestures::default();
    let mut line_buf = Vec::new();
    let probes = GoneProbes::default();
    // Keep a single writer pinned across reads: neither a probe wakeup nor
    // inbound traffic may cancel a partial NDJSON frame.
    let writer = write_gnome_commands(write_half, out_rx, &probes, &lease);
    tokio::pin!(writer);
    loop {
        line_buf.clear();
        // Allow up to `MAX_BRIDGE_FRAME_BYTES` JSON body PLUS `\r\n` (`R1-L2`).
        let mut limited = (&mut reader).take((MAX_BRIDGE_FRAME_BYTES as u64) + 3);
        let read = tokio::select! {
            () = &mut writer => break,
            read = limited.read_until(b'\n', &mut line_buf) => read,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed_len = line_buf
                    .strip_suffix(b"\n")
                    .map_or(line_buf.as_slice(), |s| s.strip_suffix(b"\r").unwrap_or(s))
                    .len();
                if trimmed_len > MAX_BRIDGE_FRAME_BYTES || !line_buf.ends_with(b"\n") {
                    eprintln!("WARN: GNOME bridge frame exceeded 1 MiB cap; closing connection");
                    break;
                }
                match parse_gnome_line(&line_buf) {
                    Ok(msg) => {
                        // Serialize dispatch (including sink publication) with epoch
                        // replacement. Never hold the gate across socket I/O.
                        let current = lease
                            .publication
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *current != Some(lease.epoch) {
                            break;
                        }
                        if !ready && !matches!(msg, GnomeBridgeToDaemon::Hello { .. }) {
                            break;
                        }
                        ready = true;
                        handle_gnome_incoming_msg(
                            msg,
                            lease.epoch,
                            &lease.shared,
                            &lease.sink,
                            &lease.clock,
                            &probes,
                            &mut gestures,
                        );
                    }
                    Err(err) => {
                        eprintln!("WARN: malformed GNOME bridge message: {err}");
                        break;
                    }
                }
            }
        }
    }
}

impl Drop for GnomeClientLease {
    fn drop(&mut self) {
        // EOF and cancellation share one retirement path. Never emit WindowDestroyed.
        let mut current = self
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *current != Some(self.epoch) {
            return;
        }
        let stale_rpcs = {
            let mut g = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.outbound.as_ref().is_none_or(|(e, _)| *e != self.epoch) {
                return;
            }
            g.outbound = None;
            g.ready = false;
            g.configure_tracker.clear();
            g.pending_restore.clear();
            g.last_pointer_query = None;
            g.foreground = None;
            g.binding_replay.revoke();
            g.binding_replay = BindingReplay::default();
            std::mem::take(&mut g.pending_rpcs)
        };
        *current = None;
        (self.sink)(PlatformEvent::BridgeDragCancelled { at: (self.clock)() });
        drop(current);
        for token in stale_rpcs.into_keys() {
            (self.sink)(PlatformEvent::RpcResult {
                token: CommandToken(token),
                result: Err(PlatformError::BridgeDisconnected),
                at: (self.clock)(),
            });
        }
    }
}

#[allow(clippy::too_many_lines)]
fn handle_gnome_incoming_msg(
    msg: GnomeBridgeToDaemon,
    epoch: u64,
    shared: &Arc<Mutex<GnomeSharedState>>,
    sink: &WaylandEventSink,
    clock_now: &Arc<dyn Fn() -> SimInstant + Send + Sync>,
    probes: &GoneProbes,
    gestures: &mut crate::gesture::Gestures,
) {
    let now = (clock_now)();
    // Older extensions used WindowGone both for absent entries and for
    // exceptions on live windows. Confirm absence without a destructive Hello.
    let msg = match msg {
        GnomeBridgeToDaemon::TitlesResult { token, entries } if token >= PROBE_TOKEN_BASE => {
            let Some(window_id) = probes.confirm(token, &entries) else {
                return;
            };
            GnomeBridgeToDaemon::WindowDestroyed { window_id }
        }
        other => other,
    };
    match msg {
        GnomeBridgeToDaemon::Hello {
            monitors,
            windows,
            is_reconnect,
            ..
        } => {
            probes.clear();
            gestures.reconcile();
            let mon_infos: Vec<_> = monitors
                .iter()
                .map(crate::protocol::WaylandMonitorWire::to_monitor_info)
                .collect();
            let max_scale_ceil = mon_infos
                .iter()
                .map(|m| {
                    #[allow(clippy::cast_possible_truncation)]
                    let ceil = m.scale_factor.ceil().clamp(1.0, 16.0) as i32;
                    ceil
                })
                .max()
                .unwrap_or(1);
            let live_windows: Vec<_> = windows
                .iter()
                .filter_map(classify_gnome_wire_window)
                .collect();
            let mut snapshot = aero_platform::backend::GnomeSnapshot {
                epoch,
                owned: BTreeSet::new(),
                ambiguous: BTreeSet::new(),
            };
            let mut seen = BTreeSet::new();
            for w in &windows {
                let handle = PlatformWindowHandle(w.window_id);
                if !seen.insert(handle)
                    || w.hidden_by_aerogrid.is_none()
                    || (!w.is_minimized && w.hidden_by_aerogrid == Some(true))
                {
                    snapshot.ambiguous.insert(handle);
                    snapshot.owned.remove(&handle);
                } else if w.is_minimized && w.hidden_by_aerogrid == Some(true) {
                    snapshot.owned.insert(handle);
                }
            }
            // Update XWayland handle & scale tracking and clear in-flight configure expectations.
            {
                let mut g = match shared.lock() {
                    Ok(guard) => guard,
                    Err(p) => p.into_inner(),
                };
                if g.outbound
                    .as_ref()
                    .is_none_or(|(current, _)| *current != epoch)
                {
                    return;
                }
                let first = !g.ready;
                if first && g.foreground.as_ref().is_some_and(|f| !f.admitted) {
                    g.foreground = None;
                }
                g.ready = true;
                g.configure_tracker.clear();
                g.max_scale_ceil = max_scale_ceil;
                g.xwayland_handles.clear();
                for w in &live_windows {
                    if w.is_xwayland {
                        g.xwayland_handles.insert(w.handle);
                    }
                }
                g.cache.refresh_pending = false;
                // Order replay before any updates triggered by publication.
                // Same-stream refreshes must not disrupt modal grabs.
                if first || is_reconnect {
                    g.replay();
                }
            }
            (sink)(PlatformEvent::BridgeReconnected {
                gnome: Some(Box::new(snapshot)),
                monitors: mon_infos,
                live_windows,
                minimize_ownership_known: windows.iter().all(|w| w.hidden_by_aerogrid.is_some()),
                at: now,
            });
        }
        GnomeBridgeToDaemon::MonitorsChanged { monitors } => {
            let mon_infos: Vec<_> = monitors
                .iter()
                .map(crate::protocol::WaylandMonitorWire::to_monitor_info)
                .collect();
            let max_scale_ceil = mon_infos
                .iter()
                .map(|m| {
                    #[allow(clippy::cast_possible_truncation)]
                    let ceil = m.scale_factor.ceil().clamp(1.0, 16.0) as i32;
                    ceil
                })
                .max()
                .unwrap_or(1);
            if let Ok(mut g) = shared.lock() {
                g.max_scale_ceil = max_scale_ceil;
            }
            (sink)(PlatformEvent::MonitorTopologyChanged {
                epoch,
                monitors: mon_infos,
            });
        }
        GnomeBridgeToDaemon::WindowCreated { window } => {
            probes.cancel(window.window_id);
            if let Some(info) = classify_gnome_wire_window(&window) {
                if info.is_xwayland
                    && let Ok(mut g) = shared.lock()
                {
                    g.xwayland_handles.insert(info.handle);
                }
                (sink)(PlatformEvent::WindowCreated { info, at: now });
            }
        }
        GnomeBridgeToDaemon::WindowDestroyed { window_id } => {
            probes.cancel(window_id);
            let handle = PlatformWindowHandle(window_id);
            if let Ok(mut g) = shared.lock() {
                g.configure_tracker.remove(handle);
                g.xwayland_handles.remove(&handle);
            }
            (sink)(PlatformEvent::WindowDestroyed { handle, at: now });
        }
        GnomeBridgeToDaemon::WindowFocused {
            window_id,
            explicit_user_click,
        } => {
            (sink)(PlatformEvent::WindowFocused {
                handle: window_id.map(PlatformWindowHandle),
                explicit_user_click,
                at: now,
            });
        }
        GnomeBridgeToDaemon::WindowGeometryObserved {
            window_id,
            rect,
            left_mouse_down,
        } => {
            let handle = PlatformWindowHandle(window_id);
            let settled = shared.lock().ok().and_then(|mut g| {
                let tol = g.tolerance_for(handle);
                g.configure_tracker.observe(handle, rect, tol)
            });
            if let Some((tx_gen, observed_rect)) = settled {
                (sink)(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::Applied {
                        handle,
                        tx_gen,
                        observed_rect,
                    },
                    at: now,
                });
            }
            (sink)(PlatformEvent::WindowGeometryObserved {
                handle,
                rect,
                left_mouse_down,
                at: now,
            });
        }
        GnomeBridgeToDaemon::WindowTitleChanged { window_id, title } => {
            (sink)(PlatformEvent::WindowTitleChanged {
                handle: PlatformWindowHandle(window_id),
                title,
                at: now,
            });
        }
        GnomeBridgeToDaemon::WindowStateChanged {
            window_id,
            is_native_fullscreen,
            is_minimized,
        } => {
            (sink)(PlatformEvent::WindowStateChanged {
                handle: PlatformWindowHandle(window_id),
                is_native_fullscreen,
                is_minimized,
                is_app_hidden: None,
                at: now,
            });
        }
        GnomeBridgeToDaemon::ExternalActivateWindowRequested { window_id } => {
            (sink)(PlatformEvent::ExternalActivateWindowRequested {
                handle: PlatformWindowHandle(window_id),
                at: now,
            });
        }
        GnomeBridgeToDaemon::PointerMoved {
            point,
            hit_kind,
            hit_window_id,
        } => {
            let hit = match hit_kind.as_str() {
                "window" => hit_window_id.map_or(PointerHit::Unknown, |id| {
                    PointerHit::OsWindow(PlatformWindowHandle(id))
                }),
                "non_window_ui" => PointerHit::NonWindowUi,
                _ => PointerHit::Unknown,
            };
            (sink)(PlatformEvent::PointerMoved {
                point,
                hit,
                at: now,
            });
        }
        GnomeBridgeToDaemon::UserDragStarted {
            window_id,
            gesture_id,
            alt_move_start,
        } => {
            gestures.start(
                PlatformWindowHandle(window_id),
                gesture_id,
                alt_move_start,
                now,
                |event| sink(event),
            );
        }
        GnomeBridgeToDaemon::UserDragEnded {
            window_id,
            gesture_id,
            final_rect,
            pointer,
        } => {
            if !gestures.finish(PlatformWindowHandle(window_id), gesture_id) {
                return;
            }
            (sink)(PlatformEvent::UserDragEnded {
                move_only: false,
                handle: PlatformWindowHandle(window_id),
                final_rect,
                pointer,
                at: now,
            });
        }
        GnomeBridgeToDaemon::HotkeyTriggered { binding_id } => {
            (sink)(PlatformEvent::HotkeyTriggered {
                binding_id,
                at: now,
            });
        }
        GnomeBridgeToDaemon::TrayAction {
            action,
            workspace,
            token,
        } => {
            let parsed = match action.as_str() {
                "EditConfig" | "OpenAppRules" | "AppSettings" => {
                    let Ok(g) = shared.lock() else { return };
                    let Some(state) = &g.cache.tray_state else {
                        return;
                    };
                    if workspace.is_some()
                        || g.read_only
                        || !g.ready
                        || state.read_only
                        || !state.config_editor
                        || g.outbound.as_ref().is_none_or(|(id, _)| *id != epoch)
                    {
                        return;
                    }
                    let active = state.enabled && g.cache.runtime_config.wm_active;
                    match (action.as_str(), token) {
                        ("EditConfig", None) if active || !state.enabled => {
                            Some(aero_platform::TrayAction::EditConfig)
                        }
                        ("OpenAppRules", None) if active || !state.enabled => {
                            Some(aero_platform::TrayAction::OpenAppRules)
                        }
                        ("AppSettings", Some(token))
                            if active
                                && token != 0
                                && state
                                    .workspace_window_tokens
                                    .iter()
                                    .any(|row| row.contains(&token)) =>
                        {
                            Some(aero_platform::TrayAction::AppSettings(token))
                        }
                        _ => None,
                    }
                }
                _ if token.is_some() => None,
                _ => parse_wire_tray_action(&action, workspace),
            };
            if let Some(parsed) = parsed {
                (sink)(PlatformEvent::TrayAction {
                    action: parsed,
                    at: now,
                });
            }
        }
        GnomeBridgeToDaemon::FrameApplied {
            window_id,
            tx_gen,
            observed_rect,
        } => {
            (sink)(PlatformEvent::GnomeFrameApplied {
                handle: PlatformWindowHandle(window_id),
                tx_gen,
                epoch,
                at: now,
            });
            // Route through `AsyncConfigureTracker` so stale pre-configure rects do NOT trip
            // Brain's `Clamped` circuit breaker (`R1-C3`). If already converged or unarmed (e.g.
            // native fullscreen), emit `ApplyOutcome::Applied` immediately.
            let handle = PlatformWindowHandle(window_id);
            let immediate = match shared.lock() {
                Ok(mut g) => {
                    if g.configure_tracker.is_armed_for(handle, tx_gen) {
                        let tol = g.tolerance_for(handle);
                        g.configure_tracker.observe(handle, observed_rect, tol)
                    } else {
                        Some((tx_gen, observed_rect))
                    }
                }
                Err(_) => Some((tx_gen, observed_rect)),
            };
            if let Some((settled_gen, rect)) = immediate {
                (sink)(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::Applied {
                        handle,
                        tx_gen: settled_gen,
                        observed_rect: rect,
                    },
                    at: now,
                });
            }
        }
        GnomeBridgeToDaemon::WindowHidden { window_id, tx_gen } => {
            let handle = PlatformWindowHandle(window_id);
            if let Ok(mut g) = shared.lock() {
                // A newer show may already be awaiting its client commit (#107).
                g.configure_tracker.remove_through(handle, tx_gen);
            }
            (sink)(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Hidden { handle, tx_gen },
                at: now,
            });
        }
        GnomeBridgeToDaemon::WindowGone { window_id, .. } => {
            probes.request(window_id);
        }
        GnomeBridgeToDaemon::FocusApplied {
            focus_gen,
            window_id,
        } => {
            (sink)(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied {
                    focus_gen,
                    target: window_id.map(PlatformWindowHandle),
                },
                at: now,
            });
        }
        GnomeBridgeToDaemon::BindingsResult {
            token,
            mode,
            ok,
            warnings,
        } => {
            if token == 0 || token >= PROBE_TOKEN_BASE {
                // Consume once, serialized with live admission. Never call
                // the sink with the sender lock held.
                let current = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .binding_replay
                    .consume(token, &mode, ok);
                if let Some(permit) = current {
                    (sink)(PlatformEvent::GnomeBindingReplayFailed { permit, at: now });
                }
            } else if let Some(PendingRpc::Bindings(mode)) =
                take_pending_rpc(shared, token, &PendingRpc::Bindings(mode))
            {
                let result = if ok {
                    Ok(RpcPayload::BindingsApplied { mode, warnings })
                } else {
                    Err(PlatformError::OsError(warnings.join("; ")))
                };
                (sink)(PlatformEvent::RpcResult {
                    token: CommandToken(token),
                    result,
                    at: now,
                });
            }
        }
        GnomeBridgeToDaemon::CloseResult {
            token,
            closed,
            error,
        } => {
            if take_pending_rpc(shared, token, &PendingRpc::Close).is_some() {
                let result = if let Some(msg) = error {
                    Err(PlatformError::OsError(msg))
                } else {
                    Ok(RpcPayload::CloseDispatched { closed })
                };
                (sink)(PlatformEvent::RpcResult {
                    token: CommandToken(token),
                    result,
                    at: now,
                });
            }
        }
        GnomeBridgeToDaemon::TitlesResult { token, entries } => {
            if take_pending_rpc(shared, token, &PendingRpc::Titles).is_some() {
                let mapped = entries
                    .into_iter()
                    .map(|e| (PlatformWindowHandle(e.window_id), e.title))
                    .collect();
                (sink)(PlatformEvent::RpcResult {
                    token: CommandToken(token),
                    result: Ok(RpcPayload::WindowTitles(mapped)),
                    at: now,
                });
            }
        }
        GnomeBridgeToDaemon::DebugInfoResult { token, info, error } => {
            if take_pending_rpc(shared, token, &PendingRpc::DebugInfo).is_some() {
                let result = match (info, error) {
                    (Some(text), _) => Ok(RpcPayload::WindowDebugInfo(text)),
                    (None, Some(err)) => Err(PlatformError::OsError(err)),
                    (None, None) => Err(PlatformError::WindowGone),
                };
                (sink)(PlatformEvent::RpcResult {
                    token: CommandToken(token),
                    result,
                    at: now,
                });
            }
        }
        GnomeBridgeToDaemon::PointerPosition { token, point } => {
            if take_pending_rpc(shared, token, &PendingRpc::Pointer).is_some() {
                (sink)(PlatformEvent::RpcResult {
                    token: CommandToken(token),
                    result: Ok(RpcPayload::PointerPosition(point)),
                    at: now,
                });
            }
        }
        GnomeBridgeToDaemon::NativeWindowStateResult {
            token,
            changed,
            active,
            error,
        } => {
            if take_pending_rpc(shared, token, &PendingRpc::NativeWindowState).is_some() {
                let result = if let Some(err) = error {
                    Err(PlatformError::OsError(err))
                } else {
                    Ok(RpcPayload::NativeWindowStateApplied { changed, active })
                };
                (sink)(PlatformEvent::RpcResult {
                    token: CommandToken(token),
                    result,
                    at: now,
                });
            }
        }
        GnomeBridgeToDaemon::RestoreSummary {
            token,
            restored,
            failed,
        } => {
            let reply = shared
                .lock()
                .ok()
                .and_then(|mut g| g.pending_restore.remove(&token));
            if let Some(tx) = reply {
                let _ = tx.send(RestoreSummary { restored, failed });
            }
        }
    }
}

fn take_pending_rpc(
    shared: &Arc<Mutex<GnomeSharedState>>,
    token: u64,
    reply: &PendingRpc,
) -> Option<PendingRpc> {
    if token == 0 {
        return None;
    }
    let mut g = shared.lock().ok()?;
    if g.pending_rpcs.get(&token) != Some(reply) {
        return None;
    }
    g.pending_rpcs.remove(&token)
}
