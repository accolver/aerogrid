//! Linux KDE Plasma 6 `KWin` [`PlatformBackend`] (`TDD.md §8.3`, `R1-C1`, `R2-C3`, `R2-C5`).
//!
//! Hard invariants enforced here:
//! - `#[zbus::interface(name = "org.aerogrid.KWinBridge")]` methods take strictly `&self`
//!   (NEVER `&mut self` across `.await`!) with short-lived `std::sync::Mutex` + instant oneshot
//!   supersession + 12 s heartbeat (`< 25 s` `KWin` `DBusCall` timeout, `R2-C3`).
//! - Pure string-signature D-Bus RPCs (`PollCommands(s)->s`, `PushEventBatch(s)->b`, `R1-C1`).
//! - Fresh per-RPC D-Bus caller auth (`GetConnectionUnixUser == geteuid()` AND
//!   `GetConnectionUnixProcessID == GetConnectionUnixProcessID(kwin_bus_name)`).
//! - Direct pure-`zbus` `StatusNotifierItem` + `com.canonical.dbusmenu` tray (`R2-H1`).
//! - `KGlobalAccel` 4-int `[combo, 0, 0, 0]` + `0x6` flag + 3-step cleanup (`R1-C2`, `R1-H6`).
//! - One-shot `--recover-only` via unique `0600` `O_EXCL | O_NOFOLLOW` `KWin` `/Scripting` script
//!   + 3-step `KGlobalAccel` cleanup (`R2-C5`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot, watch};
use tokio::task::JoinHandle;
use zbus::fdo::{self, DBusProxy};
use zbus::names::BusName;
use zbus::{Connection, Proxy, interface};

use aero_backend_linux_common::LinuxAuxWorker;
use aero_backend_linux_common::fs_sec::linux::create_exclusive_file_0600;
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, NativeWindowStateOp,
    PlatformBackend, PlatformError, PlatformEvent, PlatformWindowHandle, Point, RecoveryEntry,
    RestoreSummary, RpcPayload, RuntimeBackendConfig, SimInstant, TrayMenuState, VolumeOp,
    WindowHideOp, WindowShowMoveOp,
};

use crate::WaylandError;
use crate::detect::KDE_KWIN_BUS_NAME;
use crate::gnome::WaylandEventSink;
use crate::kde_capabilities;
use crate::keymap::{encode_kde_binding, mode_needs_modal_grab};
use crate::kglobalaccel::{
    KGLOBALACCEL_BUS_NAME, KGlobalAccelActionMap, cleanup_aerogrid_shortcuts,
    register_mode_shortcuts, spawn_listener,
};
use crate::lock_watcher::{LockStateEmitter, spawn_lock_watchers};
use crate::protocol::{
    KWinBridgeEvent, KWinCommand, KWinFocusWire, KWinHideWire, KWinModalBindingWire,
    KWinPollResponse, KWinShowMoveWire, parse_kwin_event_batch, parse_kwin_poll_request,
};
use crate::reconciler::{
    ASYNC_CONFIGURE_SETTLE_US, AsyncConfigureTracker, BridgeReconnectCache, KWinHandleBijection,
    classify_kde_with_extensions,
};
use crate::sni_tray::{SNI_WATCHER_BUS_NAME, SniTrayHandle};

pub(crate) mod extensions;
pub(crate) mod service;
#[doc(hidden)]
pub use service::KdeServiceWitness;
mod wal_trace;
#[doc(hidden)]
pub use wal_trace::{KwinDelivery, KwinWalTrace};

/// Well-known D-Bus name owned by `aerogrid-daemon` for the KDE Plasma 6 `KWin` bridge.
pub const KWIN_BRIDGE_BUS_NAME: &str = "org.aerogrid.KWinBridge";
/// Object path exported for `org.aerogrid.KWinBridge`.
pub const KWIN_BRIDGE_OBJECT_PATH: &str = "/org/aerogrid/KWinBridge";
/// Long-poll heartbeat ceiling (`12 s` strictly `< 25 s` `KWin` `DBusCall` timeout, `AGENTS.md §4`).
pub const KWIN_POLL_HEARTBEAT: Duration = Duration::from_secs(12);
/// Bounded queued command cap between Brain and `KWin` bridge (`AGENTS.md §5.2`).
const MAX_KWIN_PENDING_CMDS: usize = 256;

/// Startup configuration for [`KdeBackend`].
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct KdeBackendConfig {
    pub bridge_bus_name: String,
    pub kwin_bus_name: String,
    pub kglobalaccel_bus_name: String,
    pub sni_watcher_bus_name: String,
    pub include_system_lock_bus: bool,
    pub initial_keymap: CompiledKeymap,
    pub use_physical_preset: bool,
    pub kde_modal_overlay: bool,
    pub read_only: bool,
    pub clock_origin: Option<Instant>,
    #[doc(hidden)]
    pub wal_trace: Option<Arc<KwinWalTrace>>,
}

impl KdeBackendConfig {
    #[must_use]
    pub fn new(initial_keymap: CompiledKeymap) -> Self {
        Self {
            bridge_bus_name: KWIN_BRIDGE_BUS_NAME.to_owned(),
            kwin_bus_name: KDE_KWIN_BUS_NAME.to_owned(),
            kglobalaccel_bus_name: KGLOBALACCEL_BUS_NAME.to_owned(),
            sni_watcher_bus_name: SNI_WATCHER_BUS_NAME.to_owned(),
            include_system_lock_bus: true,
            initial_keymap,
            use_physical_preset: false,
            kde_modal_overlay: true,
            read_only: false,
            clock_origin: None,
            wal_trace: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitWake {
    NewCommands,
    Superseded,
}

#[derive(Default)]
enum BatchCursor {
    #[default]
    Legacy,
    Snapshot(u64),
    Accepted(u64),
}

impl BatchCursor {
    fn sequence(&self) -> Option<u64> {
        match self {
            Self::Legacy => None,
            Self::Snapshot(n) | Self::Accepted(n) => Some(*n),
        }
    }
}

#[derive(Clone, Copy)]
enum DirectReadback {
    Fullscreen,
    SilentExpiry,
}

#[derive(Clone, Copy)]
struct WindowCommand {
    seq: u64,
    tx_gen: u64,
    unhide: bool,
    readback: Option<DirectReadback>,
}

struct PendingRestore {
    seq: u64,
    handles: Vec<PlatformWindowHandle>,
    reply: std_mpsc::SyncSender<RestoreSummary>,
}

#[derive(Default)]
struct KWinBridgeState {
    extensions: BTreeSet<String>,
    wal_trace: Option<Arc<KwinWalTrace>>,
    bindings_closed: bool,
    witness: Option<Arc<KdeServiceWitness>>,
    fenced: bool,
    batch_cursor: BatchCursor,
    gestures: crate::gesture::Gestures,
    daemon_epoch: u64,
    next_seq: u64,
    /// Highest sequence included in a non-superseded reply for this script.
    offered_through_seq: u64,
    /// Highest sequence evicted due to bounded replay-buffer overflow (`R1-C4`).
    dropped_through_seq: u64,
    active_bridge_id: Option<String>,
    retired_bridge_ids: BTreeSet<String>,
    /// Bounded 256-entry `(seq, command)` replay buffer retained until acknowledged via
    /// `KWinPollRequest.last_ack_seq` (`TDD.md §8.3`, `R1-C4`).
    replay_buffer: VecDeque<(u64, KWinCommand)>,
    poll_generation: u64,
    waiter: Option<oneshot::Sender<WaitWake>>,
    handles: KWinHandleBijection,
    cache: BridgeReconnectCache,
    pending_rpcs: BTreeMap<u64, (CommandToken, Option<String>)>,
    pending_modal_bindings: Option<(CommandToken, Arc<CompiledKeymap>, u64)>,
    active_modal_token: Option<CommandToken>,
    cached_bindings_token: Option<CommandToken>,
    modal_clear_gen: Option<u64>,
    pending_restore: BTreeMap<u64, PendingRestore>,
    last_hide: BTreeMap<PlatformWindowHandle, u64>,
    configure_tracker: AsyncConfigureTracker,
    /// Latest show or hide per live handle, independent of replay acknowledgement.
    window_commands: BTreeMap<PlatformWindowHandle, WindowCommand>,
    configure_notify: Arc<Notify>,
    xwayland_handles: BTreeSet<PlatformWindowHandle>,
    max_scale_ceil: i32,
}

impl KWinBridgeState {
    fn fault(&self, bit: u64) {
        if let Some(w) = &self.witness {
            w.fault(bit);
        }
    }

    fn superseded_poll(&self) -> fdo::Result<String> {
        self.fault(service::POLL);
        serde_json::to_string(&KWinPollResponse {
            daemon_epoch: self.daemon_epoch,
            seq: self.next_seq,
            superseded: true,
            resync_required: false,
            commands: Vec::new(),
        })
        .map_err(|err| fdo::Error::Failed(format!("serialize poll response: {err}")))
    }

    fn tolerance_for(&self, handle: PlatformWindowHandle) -> i32 {
        let base = 2i32;
        if self.xwayland_handles.contains(&handle) {
            base.saturating_add(self.max_scale_ceil.max(1))
        } else {
            base
        }
    }

    fn enter_modal_overlay(&mut self, token: u64, keymap: &CompiledKeymap) {
        let physical = self.cache.runtime_config.use_physical_preset;
        let bindings: Vec<KWinModalBindingWire> = keymap
            .bindings
            .iter()
            .filter_map(|b| encode_kde_binding(b, physical, true).ok())
            .map(|enc| enc.to_modal_wire())
            .collect();
        self.push_command(KWinCommand::EnterModalOverlay { token, bindings });
    }

    fn push_command(&mut self, cmd: KWinCommand) {
        self.next_seq = self.next_seq.saturating_add(1);
        if self.replay_buffer.len() >= MAX_KWIN_PENDING_CMDS {
            self.fault(service::REPLAY);
            if let Some((dropped_seq, _)) = self.replay_buffer.pop_front() {
                if let Some(trace) = &self.wal_trace {
                    trace.evict(dropped_seq);
                }
                self.dropped_through_seq = self.dropped_through_seq.max(dropped_seq);
                if dropped_seq > self.offered_through_seq {
                    self.window_commands.retain(|_, cmd| cmd.seq != dropped_seq);
                }
            }
        }
        self.replay_buffer.push_back((self.next_seq, cmd));
        if let Some(tx) = self.waiter.take() {
            let _ = tx.send(WaitWake::NewCommands);
        }
    }

    fn prune_acked(&mut self, last_ack_seq: u64) {
        while self
            .replay_buffer
            .front()
            .is_some_and(|(seq, _)| *seq <= last_ack_seq)
        {
            let _ = self.replay_buffer.pop_front();
        }
    }

    fn supersede(
        &mut self,
        handle: PlatformWindowHandle,
        tx_gen: u64,
        fullscreen: bool,
        unhide: bool,
    ) {
        self.configure_tracker.remove(handle);
        if let Some(trace) = &self.wal_trace {
            trace.supersede(handle, tx_gen);
        }
        self.window_commands.insert(
            handle,
            WindowCommand {
                seq: self.next_seq.saturating_add(1),
                tx_gen,
                readback: fullscreen.then_some(DirectReadback::Fullscreen),
                unhide,
            },
        );
    }

    fn offered(&self, handle: PlatformWindowHandle, tx_gen: u64) -> Option<WindowCommand> {
        self.window_commands
            .get(&handle)
            .copied()
            .filter(|cmd| cmd.seq <= self.offered_through_seq && cmd.tx_gen == tx_gen)
    }

    fn expire_configures(
        &mut self,
        now: SimInstant,
    ) -> Vec<(PlatformWindowHandle, u64, aero_platform::Rect)> {
        self.configure_tracker
            .expire_with_silence(now, |handle, tx_gen| {
                if let Some(cmd) = self
                    .window_commands
                    .get_mut(&handle)
                    .filter(|c| c.tx_gen == tx_gen)
                {
                    cmd.readback = Some(DirectReadback::SilentExpiry);
                }
            })
    }

    fn offer_configures(&mut self, now: SimInstant) {
        // Replay never extends (or resurrects) an expectation. A single reply
        // can contain multiple generations for the same window.
        for (seq, cmd) in self
            .replay_buffer
            .iter()
            .rev()
            .take_while(|(seq, _)| *seq > self.offered_through_seq)
        {
            let KWinCommand::ShowAndMove { ops } = cmd else {
                continue;
            };
            for op in ops {
                let Some(handle) = self.handles.handle_for(&op.internal_id) else {
                    continue;
                };
                if !op.is_native_fullscreen
                    && self
                        .window_commands
                        .get(&handle)
                        .is_some_and(|latest| latest.seq == *seq && latest.tx_gen == op.tx_gen)
                {
                    self.configure_tracker
                        .arm(handle, op.tx_gen, op.target_rect, None, now);
                    self.configure_notify.notify_one();
                }
            }
        }
    }

    fn snapshot_unacked(&mut self, last_ack_seq: u64, now: SimInstant) -> KWinPollResponse {
        self.prune_acked(last_ack_seq);
        if let Some(trace) = &self.wal_trace {
            trace.poll(self, last_ack_seq);
        }
        let resync_required = last_ack_seq < self.dropped_through_seq;
        if let Some(w) = &self.witness {
            // ACK pruning leaves exactly the offered suffix, in seq order.
            if resync_required
                || self
                    .replay_buffer
                    .front()
                    .is_some_and(|(seq, _)| *seq <= self.offered_through_seq)
            {
                w.fault(service::REPLAY);
            }
        }
        if resync_required {
            self.dropped_through_seq = self.next_seq;
        }
        let commands: Vec<KWinCommand> = self
            .replay_buffer
            .iter()
            .filter(|(seq, _)| *seq > last_ack_seq)
            .map(|(_, cmd)| cmd.clone())
            .collect();
        // A parked poll has no new offer until it wakes. Overflow replies
        // offer the retained suffix and its resync marker together.
        if resync_required || !commands.is_empty() {
            self.offer_configures(now);
            self.offered_through_seq = self.next_seq;
        }
        KWinPollResponse {
            daemon_epoch: self.daemon_epoch,
            seq: self.next_seq,
            superseded: false,
            resync_required,
            commands,
        }
    }
}

struct KWinBridgeIface {
    witness: Option<Arc<KdeServiceWitness>>,
    #[cfg(test)]
    gates: delivery_tests::Gates,
    /// Order snapshot and event publication without holding bridge state in the sink.
    publication: Arc<AsyncMutex<()>>,
    dbus_conn: Connection,
    kwin_bus_name: String,
    kglobalaccel_bus_name: String,
    state: Arc<Mutex<KWinBridgeState>>,
    kga_action_map: Arc<Mutex<KGlobalAccelActionMap>>,
    kga_lock: Arc<AsyncMutex<()>>,
    kga_gen: Arc<AtomicU64>,
    event_sink: WaylandEventSink,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
    poll_heartbeat: Duration,
}

#[interface(name = "org.aerogrid.KWinBridge")]
impl KWinBridgeIface {
    /// Long-poll RPC taking strictly `&self` (`R2-C3` — never `&mut self` across `.await`!)
    /// and pure `s -> s` JSON signature (`R1-C1`), with `last_ack_seq` replay buffer and
    /// clean non-stealing supersession (`R1-C4`).
    #[allow(clippy::too_many_lines)]
    async fn poll_commands(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        request_json: &str,
    ) -> fdo::Result<String> {
        let observation = self.witness.as_ref().and_then(|w| w.begin());
        let rejected = |_: &fdo::Error| {
            if let Some(w) = &self.witness {
                w.fault(service::POLL);
            }
        };
        verify_kwin_caller(&self.dbus_conn, &hdr, &self.kwin_bus_name)
            .await
            .inspect_err(rejected)?;
        let req = parse_kwin_poll_request(request_json)
            .map_err(fdo::Error::InvalidArgs)
            .inspect_err(rejected)?;
        #[cfg(test)]
        if self.publication.try_lock().is_err() {
            self.gates.contended.notify_one();
        }
        let publication = self.publication.lock().await;

        let mut lost_modal_grab = false;
        let (
            immediate_env,
            reconnect_event,
            stale_rpcs,
            kga_replay,
            maybe_rx,
            effective_ack,
            generation,
        ) = {
            let mut g = match self.state.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            let snapshot = req.monitors.is_some() && req.windows.is_some();
            if req.bridge_id.is_empty() || req.bridge_id.len() > 128 {
                g.fault(service::POLL);
                return Err(fdo::Error::InvalidArgs("invalid bridge ID".into()));
            }
            if g.retired_bridge_ids.contains(&req.bridge_id) {
                return g.superseded_poll();
            }
            if !snapshot {
                if g.active_bridge_id.is_none() || req.daemon_epoch != g.daemon_epoch {
                    g.fault(service::POLL);
                    // The script's failure callback reconnects with a full snapshot.
                    return Err(fdo::Error::Failed("KWin snapshot required".into()));
                }
                if g.active_bridge_id.as_deref() != Some(req.bridge_id.as_str()) {
                    return g.superseded_poll();
                }
                if self.witness.is_some() && req.last_ack_seq != g.offered_through_seq {
                    g.fault(service::POLL);
                }
            }

            let mut recon_ev = None;
            let mut stale = Vec::new();
            let mut kga_to_replay = None;
            // Freeze the ACK at admission. A guessed queue head must not
            // consume unseen commands, even if a poll later wakes for more.
            let mut ack_seq = req.last_ack_seq.min(g.offered_through_seq);

            if snapshot {
                let reconnect = g.active_bridge_id.is_some();
                if reconnect {
                    g.fault(service::AUTHORITY);
                }
                if g.active_bridge_id.as_ref() != Some(&req.bridge_id) {
                    // Never evict a tombstone and permit an old handshake to take over.
                    if g.retired_bridge_ids.len() >= 4096 {
                        return Err(fdo::Error::LimitsExceeded(
                            "bridge replacement limit".into(),
                        ));
                    }
                    if let Some(old) = g.active_bridge_id.replace(req.bridge_id.clone()) {
                        g.retired_bridge_ids.insert(old);
                    }
                    g.gestures = crate::gesture::Gestures::default();
                } else if g
                    .batch_cursor
                    .sequence()
                    .is_some_and(|n| req.batch_floor <= Some(n))
                {
                    return Err(fdo::Error::InvalidArgs(
                        "missing or stale batch floor".into(),
                    ));
                }
                if let Some(trace) = &g.wal_trace {
                    trace.handshake();
                }
                g.fenced = req.batch_floor.is_some();
                g.batch_cursor = req
                    .batch_floor
                    .map_or(BatchCursor::Legacy, BatchCursor::Snapshot);
                g.gestures.reconcile();
                g.configure_tracker.clear();
                g.window_commands.clear();
                // The old stream cannot deliver its restore replies anymore.
                g.pending_restore.clear();
                g.replay_buffer.clear();
                g.dropped_through_seq = 0;
                g.offered_through_seq = 0;
                ack_seq = g.next_seq;
                stale = g.pending_rpcs.values().map(|(tok, _)| *tok).collect();
                g.pending_rpcs.clear();
                g.pending_modal_bindings = None;
                g.active_modal_token = None;
                g.modal_clear_gen = None;

                if req.monitors.is_some() || req.windows.is_some() {
                    let monitors_wire = req.monitors.unwrap_or_default();
                    let monitors: Vec<_> = monitors_wire
                        .iter()
                        .map(crate::protocol::WaylandMonitorWire::to_monitor_info)
                        .collect();
                    let max_scale_ceil = monitors
                        .iter()
                        .map(|m| {
                            #[allow(clippy::cast_possible_truncation)]
                            let ceil = m.scale_factor.ceil().clamp(1.0, 16.0) as i32;
                            ceil
                        })
                        .max()
                        .unwrap_or(1);
                    g.max_scale_ceil = max_scale_ceil;

                    let windows_wire = req.windows.unwrap_or_default();
                    let live_uuids: BTreeSet<&str> = windows_wire
                        .iter()
                        .filter(|w| !w.internal_window)
                        .map(|w| w.internal_id.as_str())
                        .collect();
                    g.handles.retain_uuids(&live_uuids);
                    let KWinBridgeState {
                        handles, last_hide, ..
                    } = &mut *g;
                    last_hide.retain(|h, _| handles.uuid_for(*h).is_some());

                    g.xwayland_handles.clear();
                    let live_windows: Vec<_> = windows_wire
                        .iter()
                        .filter_map(|w| {
                            if w.internal_window {
                                return None;
                            }
                            let handle = g.handles.get_or_alloc(&w.internal_id);
                            let info = classify_kde_with_extensions(handle, w, &g.extensions)?;
                            if info.is_xwayland {
                                g.xwayland_handles.insert(handle);
                            }
                            Some(info)
                        })
                        .collect();
                    if let Some(w) = self.witness.as_ref().filter(|_| observation.is_some()) {
                        w.snapshot(&g, &live_windows);
                    }
                    recon_ev = Some(PlatformEvent::BridgeReconnected {
                        gnome: None,
                        monitors,
                        live_windows,
                        minimize_ownership_known: windows_wire
                            .iter()
                            .all(|w| w.hidden_by_aerogrid.is_some()),
                        at: (self.clock_now)(),
                    });
                    // Replay cached runtime config + active bindings on reconnect (`R2-C1`, `R1-C4`).
                    let rc = g.cache.runtime_config;
                    g.push_command(KWinCommand::UpdateRuntimeConfig {
                        wm_active: rc.wm_active,
                        kde_modal_overlay: rc.kde_modal_overlay,
                    });
                    if let Some((mode, keymap)) = g.cache.active_bindings.clone() {
                        let needs_modal = mode_needs_modal_grab(&mode, &keymap.bindings);
                        if reconnect && needs_modal {
                            // Snapshot capture closed the popup. Never grab bare keys
                            // again without a new request, even if the exit batch was lost.
                            g.cache.active_bindings = None;
                            g.cached_bindings_token = None;
                            lost_modal_grab = true;
                        } else if needs_modal && rc.kde_modal_overlay {
                            g.enter_modal_overlay(0, &keymap);
                        } else {
                            // Reserve before unlocking so terminal restore fences
                            // even a replay not yet handed to the executor.
                            let generation = self.kga_gen.fetch_add(1, Ordering::AcqRel) + 1;
                            kga_to_replay = Some((
                                mode,
                                keymap,
                                g.cached_bindings_token,
                                rc.use_physical_preset,
                                generation,
                            ));
                        }
                    }
                }
            }

            // Only accepted polls supersede an earlier call, including an
            // already-signalled waiter whose oneshot sender has been taken.
            g.poll_generation = g.poll_generation.wrapping_add(1);
            let snap = g.snapshot_unacked(ack_seq, (self.clock_now)());
            if let Some(w) = g.witness.as_ref().filter(|_| observation.is_some()) {
                w.admit_poll(!snap.resync_required && snap.commands.is_empty());
            }
            if snap.resync_required || !snap.commands.is_empty() {
                if let Some(old) = g.waiter.take() {
                    let _ = old.send(WaitWake::Superseded);
                }
                (
                    Some(snap),
                    recon_ev,
                    stale,
                    kga_to_replay,
                    None,
                    ack_seq,
                    g.poll_generation,
                )
            } else {
                let (tx, rx) = oneshot::channel();
                // Instant non-stealing supersession of any earlier waiter (`R2-C3`, `R1-C4`).
                if let Some(old) = g.waiter.replace(tx) {
                    let _ = old.send(WaitWake::Superseded);
                }
                (
                    None,
                    recon_ev,
                    stale,
                    kga_to_replay,
                    Some(rx),
                    ack_seq,
                    g.poll_generation,
                )
            }
        };

        for tok in stale_rpcs {
            (self.event_sink)(PlatformEvent::RpcResult {
                token: tok,
                result: Err(PlatformError::BridgeDisconnected),
                at: (self.clock_now)(),
            });
        }
        if lost_modal_grab {
            (self.event_sink)(PlatformEvent::TrayAction {
                action: aero_platform::TrayAction::ExitModeToMain,
                at: (self.clock_now)(),
            });
        }
        if let Some(ev) = reconnect_event {
            (self.event_sink)(ev);
        }
        if let Some((mode, keymap, registration, use_physical, my_gen)) = kga_replay {
            let conn = self.dbus_conn.clone();
            let service = self.kglobalaccel_bus_name.clone();
            let action_map = Arc::clone(&self.kga_action_map);
            let kga_lock = Arc::clone(&self.kga_lock);
            let kga_gen = Arc::clone(&self.kga_gen);
            tokio::spawn(async move {
                let _guard = kga_lock.lock().await;
                if kga_gen.load(Ordering::Acquire) != my_gen {
                    return;
                }
                if let Ok(report) = register_mode_shortcuts(
                    &conn,
                    &service,
                    &mode,
                    &keymap.bindings,
                    use_physical,
                    false,
                )
                .await
                    && let Ok(mut map) = action_map.lock()
                    && kga_gen.load(Ordering::Acquire) == my_gen
                {
                    *map = KGlobalAccelActionMap::new(mode, registration, report.action_to_binding);
                }
            });
        }

        drop(publication);
        if let Some(env) = immediate_env {
            return serde_json::to_string(&env)
                .map_err(|err| fdo::Error::Failed(format!("serialize poll response: {err}")));
        }

        drop(observation); // An idle parked poll is not unfinished evidence.
        if let Some(rx) = maybe_rx {
            #[cfg(test)]
            self.gates.parked.notify_one();
            match tokio::time::timeout(self.poll_heartbeat, rx).await {
                Ok(Ok(WaitWake::Superseded) | Err(_)) => {
                    // Superseded by a newer PollCommands: return empty WITHOUT draining (`R1-C4`)!
                    return self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .superseded_poll();
                }
                Ok(Ok(WaitWake::NewCommands)) | Err(_) => {}
            }
            #[cfg(test)]
            if self.gates.pause.load(Ordering::Acquire) {
                self.gates.awake.notify_one();
                self.gates.resume.notified().await;
            }
        }

        let _observation = self.witness.as_ref().and_then(|w| w.begin());
        let env = {
            let mut g = match self.state.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            // A reconnect can reuse its script ID. Check the poll itself
            // before replaying commands on either wake or heartbeat.
            if g.poll_generation != generation {
                return g.superseded_poll();
            }
            if let Some(w) = &g.witness {
                w.wake_poll();
            }
            g.snapshot_unacked(effective_ack, (self.clock_now)())
        };
        serde_json::to_string(&env)
            .map_err(|err| fdo::Error::Failed(format!("serialize poll response: {err}")))
    }

    /// Batched event ingestion taking strictly `&self` and pure `s -> b` JSON signature (`R1-C1`).
    async fn push_event_batch(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        batch_json: &str,
    ) -> fdo::Result<bool> {
        let observation = self.witness.as_ref().and_then(|w| w.begin());
        let rejected = |_: &fdo::Error| {
            if let Some(w) = &self.witness {
                w.fault(service::BATCH);
            }
        };
        verify_kwin_caller(&self.dbus_conn, &hdr, &self.kwin_bus_name)
            .await
            .inspect_err(rejected)?;
        let batch = parse_kwin_event_batch(batch_json)
            .map_err(fdo::Error::InvalidArgs)
            .inspect_err(rejected)?;

        let _publication = self.publication.lock().await;
        let events_to_emit = {
            let mut g = match self.state.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            if batch.daemon_epoch != g.daemon_epoch
                || g.active_bridge_id.as_deref() != Some(batch.bridge_id.as_str())
            {
                g.fault(service::BATCH);
                return Ok(false);
            }
            // The publication guard also covers sink delivery: a retry cannot
            // acknowledge the original while it is still publishing events.
            if let Some(last) = g.batch_cursor.sequence()
                && batch.batch_seq <= Some(last)
            {
                g.fault(service::BATCH);
                return Ok(batch.batch_seq == Some(last)
                    && matches!(g.batch_cursor, BatchCursor::Accepted(_)));
            }
            if let Some(seq) = batch.batch_seq {
                g.batch_cursor = BatchCursor::Accepted(seq);
            }
            let now = (self.clock_now)();
            let mut out = Vec::with_capacity(batch.events.len());
            for ev in batch.events {
                if let Some(trace) = &g.wal_trace {
                    trace.receipt(&g.handles, &ev, batch.batch_seq);
                }
                reduce_kwin_event(&mut g, ev, now, &mut out);
            }
            (out, g.modal_clear_gen.take())
        };
        let (events_to_emit, clear_modal_gen) = events_to_emit;
        if let Some(my_gen) = clear_modal_gen {
            let conn = self.dbus_conn.clone();
            let service = self.kglobalaccel_bus_name.clone();
            let action_map = Arc::clone(&self.kga_action_map);
            let kga_lock = Arc::clone(&self.kga_lock);
            let kga_gen = Arc::clone(&self.kga_gen);
            tokio::spawn(async move {
                let _guard = kga_lock.lock().await;
                if kga_gen.load(Ordering::Acquire) != my_gen {
                    return;
                }
                if let Ok(mut map) = action_map.lock()
                    && kga_gen.load(Ordering::Acquire) == my_gen
                {
                    *map = KGlobalAccelActionMap::default();
                }
                let _ = cleanup_aerogrid_shortcuts(&conn, &service).await;
            });
        }

        for ev in events_to_emit {
            (self.event_sink)(ev);
        }
        drop(observation);
        Ok(true)
    }
}

/// `KWin` minimize effects suppressed while `AeroGrid` manages workspaces so window
/// hide/show transitions are instantaneous without animating down and back up.
const KWIN_MINIMIZE_EFFECTS: [&str; 2] = ["kwin4_effect_squash", "magiclamp"];

async fn suppress_kwin_minimize_effects(conn: &Connection, kwin_bus_name: &str) -> Vec<String> {
    let Ok(proxy) = Proxy::new(conn, kwin_bus_name, "/Effects", "org.kde.kwin.Effects").await
    else {
        return Vec::new();
    };
    let mut unloaded = Vec::new();
    for effect in KWIN_MINIMIZE_EFFECTS {
        let loaded = tokio::time::timeout(
            Duration::from_millis(250),
            proxy.call::<_, _, bool>("isEffectLoaded", &(effect,)),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
        if loaded
            && tokio::time::timeout(
                Duration::from_millis(250),
                proxy.call::<_, _, ()>("unloadEffect", &(effect,)),
            )
            .await
            .is_ok_and(|res| res.is_ok())
        {
            unloaded.push(effect.to_owned());
        }
    }
    unloaded
}

async fn restore_kwin_minimize_effects(conn: &Connection, kwin_bus_name: &str, effects: &[String]) {
    if effects.is_empty() {
        return;
    }
    let Ok(proxy) = Proxy::new(conn, kwin_bus_name, "/Effects", "org.kde.kwin.Effects").await
    else {
        return;
    };
    for effect in effects {
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            proxy.call::<_, _, bool>("loadEffect", &(effect.as_str(),)),
        )
        .await;
    }
}

/// Live KDE Plasma 6 `KWin` [`PlatformBackend`].
pub struct KdeBackend {
    #[cfg(test)]
    binding_gate: delivery_tests::BindingGate,
    witness: Option<Arc<KdeServiceWitness>>,
    dbus_conn: Connection,
    kwin_bus_name: String,
    kglobalaccel_bus_name: String,
    state: Arc<Mutex<KWinBridgeState>>,
    kga_action_map: Arc<Mutex<KGlobalAccelActionMap>>,
    kga_lock: Arc<AsyncMutex<()>>,
    kga_gen: Arc<AtomicU64>,
    modal_overlay_enabled: Arc<AtomicBool>,
    suppressed_kwin_effects: Arc<Mutex<Vec<String>>>,
    next_internal_token: AtomicU64,
    event_sink: WaylandEventSink,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
    aux_worker: LinuxAuxWorker,
    tray_tx: Option<watch::Sender<Option<TrayMenuState>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    runtime: TokioHandle,
}

impl std::fmt::Debug for KdeBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KdeBackend")
            .field("kwin_bus_name", &self.kwin_bus_name)
            .field(
                "modal_overlay_enabled",
                &self.modal_overlay_enabled.load(Ordering::Acquire),
            )
            .finish_non_exhaustive()
    }
}

impl KdeBackend {
    /// Exports `org.aerogrid.KWinBridge`, starts the `StatusNotifierItem` + `dbusmenu` tray,
    /// spawns `KGlobalAccel` and lock-screen listeners, and returns the ready [`KdeBackend`].
    pub async fn start(
        cfg: KdeBackendConfig,
        dbus_conn: Connection,
        event_sink: WaylandEventSink,
    ) -> Result<Arc<Self>, WaylandError> {
        Self::start_with_heartbeat(cfg, dbus_conn, event_sink, KWIN_POLL_HEARTBEAT).await
    }

    /// Same as [`Self::start`] with configurable poll heartbeat duration (used in fast D-Bus tests).
    pub async fn start_with_heartbeat(
        cfg: KdeBackendConfig,
        dbus_conn: Connection,
        event_sink: WaylandEventSink,
        poll_heartbeat: Duration,
    ) -> Result<Arc<Self>, WaylandError> {
        Self::start_inner(cfg, dbus_conn, event_sink, poll_heartbeat, None).await
    }

    #[doc(hidden)]
    pub async fn start_observed(
        cfg: KdeBackendConfig,
        dbus_conn: Connection,
        event_sink: WaylandEventSink,
        witness: Arc<KdeServiceWitness>,
    ) -> Result<Arc<Self>, WaylandError> {
        Self::start_inner(
            cfg,
            dbus_conn,
            event_sink,
            KWIN_POLL_HEARTBEAT,
            Some(witness),
        )
        .await
    }

    #[allow(clippy::too_many_lines)]
    async fn start_inner(
        cfg: KdeBackendConfig,
        dbus_conn: Connection,
        event_sink: WaylandEventSink,
        poll_heartbeat: Duration,
        witness: Option<Arc<KdeServiceWitness>>,
    ) -> Result<Arc<Self>, WaylandError> {
        let mut observers = Vec::new();
        if let Some(w) = &witness {
            for name in [&cfg.kwin_bus_name, &cfg.kglobalaccel_bus_name] {
                // Failure drops the guard, invalidating evidence only.
                if let Ok(observer) =
                    service::watch_owner(&dbus_conn, name, service::StreamGuard(w.clone())).await
                {
                    observers.push(observer);
                }
            }
        }
        let started_at = cfg.clock_origin.unwrap_or_else(Instant::now);
        let clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync> = Arc::new(move || {
            let us = u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
            SimInstant(us)
        });
        let aux_worker = LinuxAuxWorker::spawn(Arc::clone(&event_sink), Arc::clone(&clock_now));

        let daemon_epoch = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(1, |d| d.as_millis()),
        )
        .unwrap_or(1)
        .max(1);

        let mut initial_cache = BridgeReconnectCache {
            runtime_config: RuntimeBackendConfig {
                automatically_unhide_macos_hidden_apps: false,
                focus_follows_mouse: false,
                use_physical_preset: cfg.use_physical_preset,
                wm_active: !cfg.read_only,
                kde_modal_overlay: cfg.kde_modal_overlay,
            },
            ..BridgeReconnectCache::default()
        };
        if !cfg.read_only && !cfg.initial_keymap.mode.is_empty() {
            initial_cache.active_bindings = Some((
                cfg.initial_keymap.mode.clone(),
                Arc::new(cfg.initial_keymap),
            ));
        }

        let configure_notify = Arc::new(Notify::new());
        let publication = Arc::new(AsyncMutex::new(()));
        let extensions = extensions::discover().await;
        let state = Arc::new(Mutex::new(KWinBridgeState {
            extensions,
            wal_trace: cfg.wal_trace.clone(),
            bindings_closed: false,
            witness: witness.clone(),
            fenced: false,
            batch_cursor: BatchCursor::Legacy,
            gestures: crate::gesture::Gestures::default(),
            daemon_epoch,
            next_seq: 0,
            offered_through_seq: 0,
            dropped_through_seq: 0,
            active_bridge_id: None,
            retired_bridge_ids: BTreeSet::new(),
            replay_buffer: VecDeque::new(),
            poll_generation: 0,
            waiter: None,
            handles: KWinHandleBijection::new(),
            cache: initial_cache,
            pending_rpcs: BTreeMap::new(),
            pending_modal_bindings: None,
            active_modal_token: None,
            cached_bindings_token: None,
            modal_clear_gen: None,
            pending_restore: BTreeMap::new(),
            last_hide: BTreeMap::new(),
            configure_tracker: AsyncConfigureTracker::new(),
            window_commands: BTreeMap::new(),
            configure_notify: Arc::clone(&configure_notify),
            xwayland_handles: BTreeSet::new(),
            max_scale_ceil: 1,
        }));
        let kga_action_map = Arc::new(Mutex::new(KGlobalAccelActionMap::default()));
        let kga_lock = Arc::new(AsyncMutex::new(()));
        let kga_gen = Arc::new(AtomicU64::new(0));

        let iface = KWinBridgeIface {
            witness: witness.clone(),
            #[cfg(test)]
            gates: delivery_tests::Gates::default(),
            publication: Arc::clone(&publication),
            dbus_conn: dbus_conn.clone(),
            kwin_bus_name: cfg.kwin_bus_name.clone(),
            kglobalaccel_bus_name: cfg.kglobalaccel_bus_name.clone(),
            state: Arc::clone(&state),
            kga_action_map: Arc::clone(&kga_action_map),
            kga_lock: Arc::clone(&kga_lock),
            kga_gen: Arc::clone(&kga_gen),
            event_sink: Arc::clone(&event_sink),
            clock_now: Arc::clone(&clock_now),
            poll_heartbeat,
        };
        dbus_conn
            .object_server()
            .at(KWIN_BRIDGE_OBJECT_PATH, iface)
            .await
            .map_err(|err| WaylandError::Dbus(format!("export KWinBridge failed: {err}")))?;
        dbus_conn
            .request_name(cfg.bridge_bus_name.as_str())
            .await
            .map_err(|err| {
                WaylandError::Dbus(format!(
                    "request D-Bus name '{}' failed: {err}",
                    cfg.bridge_bus_name
                ))
            })?;

        let mut tasks: Vec<_> = observers.into_iter().map(tokio::spawn).collect();
        // Coalesced single-writer SNI tray task (`R1-M6` — prevents out-of-order updates).
        let tray_tx = match SniTrayHandle::start(
            dbus_conn.clone(),
            cfg.sni_watcher_bus_name.clone(),
            cfg.read_only,
            Arc::clone(&event_sink),
            Arc::clone(&clock_now),
        )
        .await
        {
            Ok(tray) => {
                let (tx, mut rx) = watch::channel::<Option<TrayMenuState>>(None);
                tasks.push(tokio::spawn(async move {
                    while rx.changed().await.is_ok() {
                        let latest = rx.borrow_and_update().clone();
                        if let Some(st) = latest {
                            tray.update_state(st).await;
                        }
                    }
                }));
                Some(tx)
            }
            Err(_) => None,
        };

        // Zero-idle-CPU `Notify`-driven 250 ms `AsyncConfigureTracker` settle reaper (`R1-C3`).
        {
            let reaper_state = Arc::clone(&state);
            let reaper_notify = Arc::clone(&configure_notify);
            let reaper_sink = Arc::clone(&event_sink);
            let reaper_clock = Arc::clone(&clock_now);
            tasks.push(tokio::spawn(async move {
                loop {
                    reaper_notify.notified().await;
                    loop {
                        let guard = publication.lock().await;
                        let now = (reaper_clock)();
                        let (expired, has_pending) = {
                            let mut g = match reaper_state.lock() {
                                Ok(guard) => guard,
                                Err(p) => p.into_inner(),
                            };
                            let exp = g.expire_configures(now);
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
                        drop(guard);
                        if !has_pending {
                            break;
                        }
                        let wait_us = {
                            let g = match reaper_state.lock() {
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
            }));
        }

        tasks.push(spawn_listener(
            dbus_conn.clone(),
            cfg.kglobalaccel_bus_name.clone(),
            Arc::clone(&kga_action_map),
            Arc::clone(&event_sink),
            Arc::clone(&clock_now),
            witness.clone().map(service::StreamGuard),
        ));

        let lock_emitter =
            LockStateEmitter::new(Arc::clone(&event_sink), Arc::clone(&clock_now), None);
        tasks.extend(spawn_lock_watchers(
            dbus_conn.clone(),
            lock_emitter,
            cfg.include_system_lock_bus,
        ));

        let suppressed_kwin_effects = Arc::new(Mutex::new(Vec::new()));
        if !cfg.read_only {
            let conn = dbus_conn.clone();
            let kwin_bus = cfg.kwin_bus_name.clone();
            let effects_slot = Arc::clone(&suppressed_kwin_effects);
            tasks.push(tokio::spawn(async move {
                let unloaded = suppress_kwin_minimize_effects(&conn, &kwin_bus).await;
                if !unloaded.is_empty()
                    && let Ok(mut guard) = effects_slot.lock()
                {
                    *guard = unloaded;
                }
            }));
        }

        Ok(Arc::new(Self {
            #[cfg(test)]
            binding_gate: delivery_tests::BindingGate::default(),
            witness,
            dbus_conn,
            kwin_bus_name: cfg.kwin_bus_name,
            kglobalaccel_bus_name: cfg.kglobalaccel_bus_name,
            state,
            kga_action_map,
            kga_lock,
            kga_gen,
            modal_overlay_enabled: Arc::new(AtomicBool::new(cfg.kde_modal_overlay)),
            suppressed_kwin_effects,
            next_internal_token: AtomicU64::new(2_000_000),
            event_sink,
            clock_now,
            aux_worker,
            tray_tx,
            tasks: Mutex::new(tasks),
            runtime: TokioHandle::current(),
        }))
    }

    fn close_bindings(&self, g: &mut KWinBridgeState) {
        g.bindings_closed = true;
        g.active_modal_token = None;
        g.cache.active_bindings = None;
        g.cached_bindings_token = None;
        g.cache.runtime_config.wm_active = false;
        self.kga_gen.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut map) = self.kga_action_map.lock() {
            *map = KGlobalAccelActionMap::default();
        }
    }

    /// Stops background tasks and auxiliary worker cleanly.
    pub fn shutdown(&self) {
        if let Ok(mut g) = self.state.lock() {
            self.close_bindings(&mut g);
        }
        if let Some(w) = &self.witness {
            // Task cancellation may not run its drop guards until after freeze.
            w.fault(service::AUTHORITY);
        }
        if let Ok(mut tasks) = self.tasks.lock() {
            for t in tasks.drain(..) {
                t.abort();
            }
        }
        self.aux_worker.stop();
    }
}

#[cfg(test)]
mod delivery_tests;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

impl Drop for KdeBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl PlatformBackend for KdeBackend {
    fn capabilities(&self) -> BackendCapabilities {
        kde_capabilities(self.modal_overlay_enabled.load(Ordering::Acquire))
    }

    fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<WindowShowMoveOp>) {
        let observation = self.witness.as_ref().and_then(|w| w.begin());
        let gone = {
            let mut g = match self.state.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            let mut wire_ops = Vec::with_capacity(ops.len());
            let mut missing = Vec::new();
            for op in ops {
                if let Some(uuid) = g.handles.uuid_for(op.handle).map(str::to_owned) {
                    g.supersede(op.handle, op.tx_gen, op.is_native_fullscreen, op.unhide);
                    wire_ops.push(KWinShowMoveWire {
                        internal_id: uuid,
                        tx_gen: op.tx_gen,
                        unhide: op.unhide,
                        target_rect: op.target_rect,
                        is_floating: op.is_floating,
                        is_native_fullscreen: op.is_native_fullscreen,
                    });
                } else {
                    missing.push((op.handle, op.tx_gen));
                }
            }
            if let Some(w) = g.witness.as_ref().filter(|_| observation.is_some())
                && (!missing.is_empty() || !wire_ops.is_empty())
            {
                w.translated(
                    &g,
                    plan_id,
                    wire_ops.iter().map(|op| op.internal_id.as_str()),
                    (
                        wire_ops.len(),
                        wire_ops.iter().filter(|op| op.unhide).count(),
                        0,
                    ),
                    !missing.is_empty(),
                );
            }
            if !wire_ops.is_empty() {
                g.push_command(KWinCommand::ShowAndMove { ops: wire_ops });
            }
            missing
        };
        for (handle, tx_gen) in gone {
            (self.event_sink)(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::WindowGone { handle, tx_gen },
                at: (self.clock_now)(),
            });
        }
    }

    fn dispatch_hide_and_focus(
        &self,
        plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    ) {
        let observation = self.witness.as_ref().and_then(|w| w.begin());
        let gone = {
            let mut g = match self.state.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            let mut wire_hides = Vec::with_capacity(hides.len());
            let mut missing = Vec::new();
            for h in &hides {
                if let Some(uuid) = g.handles.uuid_for(h.handle).map(str::to_owned) {
                    g.last_hide.insert(h.handle, h.tx_gen);
                    g.supersede(h.handle, h.tx_gen, false, false);
                    wire_hides.push(KWinHideWire {
                        internal_id: uuid,
                        tx_gen: h.tx_gen,
                    });
                } else {
                    missing.push((h.handle, h.tx_gen));
                }
            }
            let wire_focus = focus.and_then(|f| {
                let internal_id = match f.target {
                    Some(handle) => Some(g.handles.uuid_for(handle)?.to_owned()),
                    None => None,
                };
                Some(KWinFocusWire {
                    internal_id,
                    focus_gen: f.focus_gen,
                })
            });
            if let Some(w) = g.witness.as_ref().filter(|_| observation.is_some()) {
                let filtered = !missing.is_empty() || (focus.is_some() && wire_focus.is_none());
                if filtered || !wire_hides.is_empty() {
                    w.translated(
                        &g,
                        plan_id,
                        wire_hides.iter().map(|op| op.internal_id.as_str()),
                        (0, 0, wire_hides.len()),
                        filtered,
                    );
                }
            }
            let translated = wire_hides.len();
            if translated != 0 || wire_focus.is_some() {
                g.push_command(KWinCommand::HideAndFocus {
                    hides: wire_hides,
                    focus: wire_focus,
                });
            }
            if let Some(trace) = &g.wal_trace
                && (translated != 0 || !missing.is_empty())
            {
                trace.dispatch(&g, plan_id, &hides, translated);
            }
            missing
        };
        for (handle, tx_gen) in gone {
            (self.event_sink)(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::WindowGone { handle, tx_gen },
                at: (self.clock_now)(),
            });
        }
    }

    fn dispatch_warp_pointer(&self, _plan_id: u64, _point: Point) {
        // KDE omits `POINTER_WARP` capability (`TDD.md §6.1, §8.3`).
    }

    fn set_active_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
    ) {
        #[cfg(test)]
        self.binding_gate.before_lock();
        let needs_modal = mode_needs_modal_grab(mode, &keymap.bindings);
        let (my_gen, use_physical, modal, superseded) = {
            let mut g = match self.state.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            if g.bindings_closed {
                drop(g);
                (self.event_sink)(PlatformEvent::RpcResult {
                    token,
                    result: Err(PlatformError::BridgeDisconnected),
                    at: (self.clock_now)(),
                });
                return;
            }
            // Snapshot replay and terminal restore use this same admission lock.
            // Neither may reserve a newer generation against the previous mode.
            let generation = self.kga_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let use_physical = g.cache.runtime_config.use_physical_preset;
            // Only the newest registration may become the reconnect keymap.
            // Retire the old RPC even when its popup ACK was lost entirely.
            g.active_modal_token = None;
            let superseded = g
                .pending_modal_bindings
                .take()
                .and_then(|(old, _, _)| g.pending_rpcs.remove(&old.0));
            let modal = needs_modal && g.cache.runtime_config.kde_modal_overlay;
            if modal {
                g.pending_rpcs
                    .insert(token.0, (token, Some(mode.to_owned())));
                g.pending_modal_bindings = Some((token, Arc::clone(&keymap), generation));
                g.enter_modal_overlay(token.0, &keymap);
            } else {
                g.cache.active_bindings = Some((mode.to_owned(), Arc::clone(&keymap)));
                g.cached_bindings_token = Some(token);
                g.push_command(KWinCommand::ExitModalOverlay);
            }
            (generation, use_physical, modal, superseded)
        };
        if let Some((old, _)) = superseded {
            (self.event_sink)(PlatformEvent::RpcResult {
                token: old,
                result: Err(PlatformError::OsError("Mode command superseded".into())),
                at: (self.clock_now)(),
            });
        }
        if modal {
            return;
        }

        let conn = self.dbus_conn.clone();
        let service = self.kglobalaccel_bus_name.clone();
        let mode_owned = mode.to_owned();
        let action_map = Arc::clone(&self.kga_action_map);
        let kga_lock = Arc::clone(&self.kga_lock);
        let kga_gen = Arc::clone(&self.kga_gen);
        let sink = Arc::clone(&self.event_sink);
        let clock = Arc::clone(&self.clock_now);
        self.runtime.spawn(async move {
            let _guard = kga_lock.lock().await;
            if kga_gen.load(Ordering::Acquire) != my_gen {
                (sink)(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::BindingsApplied {
                        mode: mode_owned,
                        warnings: Vec::new(),
                    }),
                    at: (clock)(),
                });
                return;
            }
            let res = register_mode_shortcuts(
                &conn,
                &service,
                &mode_owned,
                &keymap.bindings,
                use_physical,
                false,
            )
            .await;
            let payload = match res {
                Ok(report) => {
                    if let Ok(mut map) = action_map.lock()
                        && kga_gen.load(Ordering::Acquire) == my_gen
                    {
                        let bindings = report.action_to_binding;
                        *map =
                            KGlobalAccelActionMap::new(mode_owned.clone(), Some(token), bindings);
                    }
                    Ok(RpcPayload::BindingsApplied {
                        mode: mode_owned,
                        warnings: report.warnings,
                    })
                }
                Err(err) => Err(PlatformError::OsError(err)),
            };
            (sink)(PlatformEvent::RpcResult {
                token,
                result: payload,
                at: (clock)(),
            });
        });
    }

    fn request_full_refresh(&self, epoch: u64) {
        let mut g = match self.state.lock() {
            Ok(guard) => guard,
            Err(p) => p.into_inner(),
        };
        g.push_command(KWinCommand::RequestFullRefresh { epoch });
    }

    fn close_window_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        _quit_if_last: bool,
    ) {
        let uuid = {
            let mut g = match self.state.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            let Some(u) = g.handles.uuid_for(handle).map(str::to_owned) else {
                drop(g);
                (self.event_sink)(PlatformEvent::RpcResult {
                    token,
                    result: Err(PlatformError::WindowGone),
                    at: (self.clock_now)(),
                });
                return;
            };
            g.pending_rpcs.insert(token.0, (token, None));
            g.push_command(KWinCommand::CloseWindow {
                token: token.0,
                internal_id: u.clone(),
            });
            u
        };
        let _ = uuid;
    }

    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>) {
        let mut g = match self.state.lock() {
            Ok(guard) => guard,
            Err(p) => p.into_inner(),
        };
        let ids: Vec<String> = handles
            .iter()
            .filter_map(|&h| g.handles.uuid_for(h).map(str::to_owned))
            .collect();
        g.pending_rpcs.insert(token.0, (token, None));
        g.push_command(KWinCommand::FetchTitles {
            token: token.0,
            internal_ids: ids,
        });
    }

    fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle) {
        let mut g = match self.state.lock() {
            Ok(guard) => guard,
            Err(p) => p.into_inner(),
        };
        let Some(uuid) = g.handles.uuid_for(handle).map(str::to_owned) else {
            drop(g);
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: (self.clock_now)(),
            });
            return;
        };
        g.pending_rpcs.insert(token.0, (token, None));
        g.push_command(KWinCommand::DumpDebugInfo {
            token: token.0,
            internal_id: uuid,
        });
    }

    fn query_pointer_position_async(&self, token: CommandToken) {
        (self.event_sink)(PlatformEvent::RpcResult {
            token,
            result: Err(PlatformError::CapabilityUnsupported(
                "KDE Plasma 6 Wayland does not expose arbitrary pointer position queries".into(),
            )),
            at: (self.clock_now)(),
        });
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
        let mut g = match self.state.lock() {
            Ok(guard) => guard,
            Err(p) => p.into_inner(),
        };
        let Some(uuid) = g.handles.uuid_for(handle).map(str::to_owned) else {
            drop(g);
            (self.event_sink)(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: (self.clock_now)(),
            });
            return;
        };
        let (op_str, fullscreen) = match op {
            NativeWindowStateOp::SetFullscreen(fs) => ("fullscreen".to_owned(), fs),
            NativeWindowStateOp::Minimize => ("minimize".to_owned(), None),
        };
        g.pending_rpcs.insert(token.0, (token, None));
        g.push_command(KWinCommand::SetNativeWindowState {
            token: token.0,
            internal_id: uuid,
            op: op_str,
            fullscreen,
        });
    }

    fn on_runtime_config_changed(&self, cfg: RuntimeBackendConfig) {
        let mut g = match self.state.lock() {
            Ok(guard) => guard,
            Err(p) => p.into_inner(),
        };
        if g.bindings_closed {
            return;
        }
        self.modal_overlay_enabled
            .store(cfg.kde_modal_overlay, Ordering::Release);
        g.cache.runtime_config = cfg;
        g.push_command(KWinCommand::UpdateRuntimeConfig {
            wm_active: cfg.wm_active,
            kde_modal_overlay: cfg.kde_modal_overlay,
        });
    }

    fn update_tray_state(&self, state: TrayMenuState) {
        if let Some(tx) = &self.tray_tx {
            let _ = tx.send(Some(state));
        }
    }

    fn activate_settings_window(&self, pid: u32, handle: Option<PlatformWindowHandle>) {
        if pid == 0 {
            return;
        }
        let mut g = match self.state.lock() {
            Ok(guard) => guard,
            Err(p) => p.into_inner(),
        };
        let internal_id = handle.and_then(|h| g.handles.uuid_for(h).map(str::to_owned));
        g.push_command(KWinCommand::ActivateWindow { internal_id, pid });
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        timeout: Duration,
    ) -> RestoreSummary {
        if let Some(w) = &self.witness {
            w.fault(service::AUTHORITY);
        }
        let deadline = Instant::now() + timeout;
        let tok = self.next_internal_token.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);
        {
            let mut g = match self.state.lock() {
                Ok(guard) => guard,
                Err(p) => p.into_inner(),
            };
            g.configure_tracker.clear();
            g.window_commands.clear();
            if let Some(trace) = &g.wal_trace {
                trace.retire(|_| true);
            }
            // Brain has stopped, but KWin can still send a fresh snapshot.
            self.close_bindings(&mut g);
            g.push_command(KWinCommand::RestoreAll { token: tok });
            let seq = g.next_seq;
            g.pending_restore.insert(
                tok,
                PendingRestore {
                    seq,
                    handles: entries.iter().map(|entry| entry.handle).collect(),
                    reply: reply_tx,
                },
            );
        }

        // Also run 3-step `KGlobalAccel` cleanup on shutdown (`R1-C2`) and restore
        // any KWin minimize effects we suppressed at startup.
        let conn = self.dbus_conn.clone();
        let kga_service = self.kglobalaccel_bus_name.clone();
        let kwin_service = self.kwin_bus_name.clone();
        let effects_to_restore = self
            .suppressed_kwin_effects
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default();
        let (kga_tx, kga_rx) = std_mpsc::sync_channel(1);
        let kga_lock = Arc::clone(&self.kga_lock);
        let cleanup = self.runtime.spawn(async move {
            let _ = tokio::time::timeout_at(deadline.into(), async {
                let _guard = kga_lock.lock().await;
                let _ = cleanup_aerogrid_shortcuts(&conn, &kga_service).await;
                restore_kwin_minimize_effects(&conn, &kwin_service, &effects_to_restore).await;
            })
            .await;
            let _ = kga_tx.send(());
        });

        let summary = if let Ok(s) =
            reply_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            s
        } else {
            if let Ok(mut g) = self.state.lock() {
                let _ = g.pending_restore.remove(&tok);
            }
            RestoreSummary {
                restored: 0,
                // Even with no in-memory entries, shutdown needs a bridge
                // confirmation before it can discard an earlier journal.
                failed: entries.len().max(1),
            }
        };
        // A fast restore reply can arrive while registration still owns the
        // shortcut lock. Give cleanup the rest of the same shutdown budget.
        let kga_rem = deadline.saturating_duration_since(Instant::now());
        if kga_rx.recv_timeout(kga_rem).is_err() {
            cleanup.abort();
        }
        summary
    }
}

/// One-shot daemon-less KDE Plasma 6 recovery (`aerogrid recover-windows`, `R2-C5`, `R1-H4`):
/// 1. Writes a unique `0600` `O_EXCL | O_NOFOLLOW` synchronous `workspace.windowList()` recovery
///    script inside `state_dir` covering BOTH tiled and managed floating dialogs.
/// 2. Loads it via `org.kde.KWin /Scripting loadScript(path, unique_name) -> i32`, executes
///    `/Scripting/Script<id> run()`, calls `stop()`, unloads it, and deletes the temporary file.
/// 3. Runs 3-step serialized `org.kde.kglobalaccel` cleanup so stale shortcuts are removed.
pub async fn recover_kde_via_kwin_scripting(
    conn: &Connection,
    kwin_bus_name: &str,
    kglobalaccel_bus_name: &str,
    state_dir: &Path,
) -> Result<(u32, usize), String> {
    struct TempCleanup(std::path::PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let script_name = format!("aerogrid-recover-{pid}-{nanos}");
    let filename = format!("{script_name}.js");
    // Broad filter recovers BOTH normal tiled windows AND managed floating dialogs hidden by
    // `main.qml` (`minimized && skipTaskbar && skipSwitcher && skipPager`, `R1-H4`).
    let script_body = concat!(
        "(function() {\n",
        "  var wins = workspace.windowList();\n",
        "  for (var i = 0; i < wins.length; i++) {\n",
        "    var w = wins[i];\n",
        "    if (w && !w.deleted && !w.internalWindow && !w.dock && !w.desktopWindow\n",
        "        && !w.specialWindow && !w.popupWindow && w.minimized\n",
        "        && w.skipTaskbar && w.skipSwitcher && w.skipPager) {\n",
        "      w.skipTaskbar = false;\n",
        "      w.skipSwitcher = false;\n",
        "      w.skipPager = false;\n",
        "      w.minimized = false;\n",
        "    }\n",
        "  }\n",
        "})();\n"
    );
    let script_path = create_exclusive_file_0600(state_dir, &filename, script_body.as_bytes())
        .map_err(|err| format!("failed creating private KDE recovery script: {err}"))?;
    let _cleanup = TempCleanup(script_path.clone());

    let path_str = script_path
        .to_str()
        .ok_or_else(|| "recovery script path is not valid UTF-8".to_owned())?;
    let scripting = Proxy::new(conn, kwin_bus_name, "/Scripting", "org.kde.kwin.Scripting")
        .await
        .map_err(|err| format!("failed creating KWin Scripting proxy: {err}"))?;

    let script_id: i32 = scripting
        .call("loadScript", &(path_str, script_name.as_str()))
        .await
        .map_err(|err| format!("KWin Scripting.loadScript failed: {err}"))?;
    if script_id < 0 {
        return Err(format!(
            "KWin Scripting.loadScript refused recovery script (returned {script_id})"
        ));
    }

    let obj_path = format!("/Scripting/Script{script_id}");
    let script_proxy = Proxy::new(
        conn,
        kwin_bus_name,
        obj_path.as_str(),
        "org.kde.kwin.Script",
    )
    .await
    .map_err(|err| format!("failed creating KWin Script proxy '{obj_path}': {err}"))?;
    let run_res: Result<(), _> = script_proxy.call("run", &()).await;
    let _: Result<(), _> = script_proxy.call("stop", &()).await;
    let _: Result<bool, _> = scripting
        .call("unloadScript", &(script_name.as_str(),))
        .await;
    run_res.map_err(|err| format!("KWin Script.run failed for '{obj_path}': {err}"))?;

    let cleaned_shortcuts = cleanup_aerogrid_shortcuts(conn, kglobalaccel_bus_name).await?;
    Ok((u32::try_from(script_id).unwrap_or(0), cleaned_shortcuts))
}

async fn verify_kwin_caller(
    conn: &Connection,
    hdr: &zbus::message::Header<'_>,
    kwin_bus_name: &str,
) -> fdo::Result<()> {
    let sender = hdr
        .sender()
        .ok_or_else(|| fdo::Error::AccessDenied("missing D-Bus sender header".to_owned()))?;
    let dbus = DBusProxy::new(conn)
        .await
        .map_err(|err| fdo::Error::Failed(format!("DBusProxy failed: {err}")))?;

    let sender_bus = BusName::from(sender.clone());
    let caller_uid = dbus
        .get_connection_unix_user(sender_bus.clone())
        .await
        .map_err(|err| fdo::Error::AccessDenied(format!("GetConnectionUnixUser failed: {err}")))?;
    let my_uid = rustix::process::geteuid().as_raw();
    if caller_uid != my_uid {
        return Err(fdo::Error::AccessDenied(format!(
            "caller uid {caller_uid} != daemon uid {my_uid}"
        )));
    }

    let sender_pid = dbus
        .get_connection_unix_process_id(sender_bus)
        .await
        .map_err(|err| {
            fdo::Error::AccessDenied(format!("GetConnectionUnixProcessID(sender) failed: {err}"))
        })?;
    let kwin_name = BusName::try_from(kwin_bus_name)
        .map_err(|err| fdo::Error::Failed(format!("invalid KWin bus name: {err}")))?;
    let kwin_pid = dbus
        .get_connection_unix_process_id(kwin_name)
        .await
        .map_err(|err| {
            fdo::Error::AccessDenied(format!(
                "GetConnectionUnixProcessID('{kwin_bus_name}') failed: {err}"
            ))
        })?;
    if sender_pid != kwin_pid {
        return Err(fdo::Error::AccessDenied(format!(
            "rejected KWinBridge caller pid {sender_pid} != {kwin_bus_name} pid {kwin_pid}"
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn reduce_kwin_event(
    g: &mut KWinBridgeState,
    ev: KWinBridgeEvent,
    now: SimInstant,
    out: &mut Vec<PlatformEvent>,
) {
    match ev {
        KWinBridgeEvent::FullSnapshot { monitors, windows } => {
            g.fault(service::AUTHORITY);
            g.gestures.reconcile();
            let mon_infos: Vec<_> = monitors
                .iter()
                .map(crate::protocol::WaylandMonitorWire::to_monitor_info)
                .collect();
            g.max_scale_ceil = mon_infos
                .iter()
                .map(|m| {
                    #[allow(clippy::cast_possible_truncation)]
                    let ceil = m.scale_factor.ceil().clamp(1.0, 16.0) as i32;
                    ceil
                })
                .max()
                .unwrap_or(1);
            let live_uuids: BTreeSet<&str> = windows
                .iter()
                .filter(|w| !w.internal_window)
                .map(|w| w.internal_id.as_str())
                .collect();
            g.handles.retain_uuids(&live_uuids);
            if let Some(trace) = &g.wal_trace {
                trace.retire(|h| g.handles.uuid_for(h).is_none());
            }
            g.last_hide.retain(|h, _| g.handles.uuid_for(*h).is_some());
            // Overflow snapshots precede execution of the retained suffix.
            // Keep its original deadlines, never pre-snapshot observations.
            // The next poll may already have acknowledged the suffix before
            // the snapshot batch arrives. ACKs are not execution receipts.
            g.window_commands
                .retain(|handle, _| g.handles.uuid_for(*handle).is_some());
            g.configure_tracker
                .reconcile_snapshot(|h| g.window_commands.contains_key(&h));
            g.xwayland_handles.clear();
            let live_windows: Vec<_> = windows
                .iter()
                .filter_map(|w| {
                    if w.internal_window {
                        return None;
                    }
                    let h = g.handles.get_or_alloc(&w.internal_id);
                    let info = classify_kde_with_extensions(h, w, &g.extensions)?;
                    if info.is_xwayland {
                        g.xwayland_handles.insert(h);
                    }
                    Some(info)
                })
                .collect();
            if let Some(w) = &g.witness
                && let Some(_guard) = w.begin()
            {
                w.snapshot(g, &live_windows);
            }
            out.push(PlatformEvent::KWinFullRefresh {
                monitors: mon_infos,
                live_windows,
                minimize_ownership_known: windows.iter().all(|w| w.hidden_by_aerogrid.is_some()),
                at: now,
            });
        }
        KWinBridgeEvent::MonitorsChanged { monitors } => {
            let mon_infos: Vec<_> = monitors
                .iter()
                .map(crate::protocol::WaylandMonitorWire::to_monitor_info)
                .collect();
            g.max_scale_ceil = mon_infos
                .iter()
                .map(|m| {
                    #[allow(clippy::cast_possible_truncation)]
                    let ceil = m.scale_factor.ceil().clamp(1.0, 16.0) as i32;
                    ceil
                })
                .max()
                .unwrap_or(1);
            out.push(PlatformEvent::MonitorTopologyChanged {
                epoch: g.daemon_epoch,
                monitors: mon_infos,
            });
        }
        KWinBridgeEvent::WindowCreated { window } => {
            if !window.internal_window {
                let h = g.handles.get_or_alloc(&window.internal_id);
                if let Some(info) = classify_kde_with_extensions(h, &window, &g.extensions) {
                    if info.is_xwayland {
                        g.xwayland_handles.insert(h);
                    }
                    out.push(PlatformEvent::WindowCreated { info, at: now });
                }
            }
        }
        KWinBridgeEvent::WindowDestroyed { internal_id } => {
            if let Some(handle) = g.handles.remove_uuid(&internal_id) {
                if let Some(trace) = &g.wal_trace {
                    trace.retire(|h| h == handle);
                }
                g.last_hide.remove(&handle);
                g.window_commands.remove(&handle);
                g.configure_tracker.remove(handle);
                g.xwayland_handles.remove(&handle);
                if g.fenced {
                    out.push(PlatformEvent::KWinRetired { handle });
                }
                out.push(PlatformEvent::WindowDestroyed { handle, at: now });
            }
        }
        KWinBridgeEvent::WindowFocused { internal_id } => {
            let handle = internal_id.and_then(|id| g.handles.handle_for(&id));
            out.push(PlatformEvent::WindowFocused {
                handle,
                explicit_user_click: false,
                at: now,
            });
        }
        KWinBridgeEvent::WindowGeometryObserved {
            internal_id,
            tx_gen,
            rect,
            left_mouse_down,
        } => {
            if let Some(handle) = g.handles.handle_for(&internal_id) {
                // Forwarding an earlier sample would also contaminate Brain's
                // coalesced geometry lane before KWin has seen this request.
                let command = g.window_commands.get(&handle);
                let captured = tx_gen.unwrap_or_else(|| command.map_or(0, |c| c.tx_gen));
                if command.is_some_and(|c| c.seq > g.offered_through_seq || captured != c.tx_gen) {
                    return;
                }
                let tol = g.tolerance_for(handle);
                if let Some((tx_gen, observed_rect)) =
                    g.configure_tracker.observe(handle, rect, tol)
                {
                    out.push(PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::Applied {
                            handle,
                            tx_gen,
                            observed_rect,
                        },
                        at: now,
                    });
                }
                out.push(PlatformEvent::ConfigureGeometryObserved {
                    handle,
                    tx_gen: captured,
                    rect,
                    left_mouse_down,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::WindowTitleChanged { internal_id, title } => {
            if let Some(handle) = g.handles.handle_for(&internal_id) {
                out.push(PlatformEvent::WindowTitleChanged {
                    handle,
                    title,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::WindowStateChanged {
            internal_id,
            is_native_fullscreen,
            is_minimized,
        } => {
            if let Some(handle) = g.handles.handle_for(&internal_id) {
                out.push(PlatformEvent::WindowStateChanged {
                    handle,
                    is_native_fullscreen,
                    is_minimized,
                    is_app_hidden: None,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::ExternalActivateWindowRequested { internal_id } => {
            if let Some(handle) = g.handles.handle_for(&internal_id) {
                out.push(PlatformEvent::ExternalActivateWindowRequested { handle, at: now });
            }
        }
        KWinBridgeEvent::UserDragStarted {
            internal_id,
            gesture_id,
        } => {
            if let Some(handle) = g.handles.handle_for(&internal_id) {
                g.gestures
                    .start(handle, gesture_id, None, now, |event| out.push(event));
            } else {
                g.gestures.fence(gesture_id);
            }
        }
        KWinBridgeEvent::UserDragEnded {
            move_only,
            internal_id,
            gesture_id,
            final_rect,
        } => {
            let Some(handle) = g.handles.handle_for(&internal_id) else {
                g.gestures.fence(gesture_id);
                return;
            };
            if g.gestures.finish(handle, gesture_id) {
                out.push(PlatformEvent::UserDragEnded {
                    move_only,
                    handle,
                    final_rect,
                    pointer: None,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::HotkeyTriggered { binding_id } => {
            g.fault(service::BATCH);
            // QML serializes ACK before keys, even across retries. A new
            // registration or snapshot disarms this stream before any replay.
            if let (Some(registration), Some((mode, keymap))) =
                (g.active_modal_token, &g.cache.active_bindings)
                && keymap.bindings.iter().any(|b| b.id == binding_id)
            {
                out.push(PlatformEvent::KdeModalHotkeyPressed {
                    binding_id,
                    registration,
                    mode: mode.clone(),
                    at: now,
                });
            }
        }
        KWinBridgeEvent::TrayAction { action, .. } => {
            // Only the modal overlay's escape hatch belongs to KWin.
            if action == "ExitModeToMain" {
                g.active_modal_token = None;
                out.push(PlatformEvent::TrayAction {
                    action: aero_platform::TrayAction::ExitModeToMain,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::ModalAck { token, ok, error } => {
            if g.bindings_closed {
                return;
            }
            let Some((_, keymap, clear_gen)) =
                g.pending_modal_bindings.take_if(|(t, _, _)| t.0 == token)
            else {
                return;
            };
            if let Some((cmd_tok, Some(mode))) = g.pending_rpcs.remove(&token) {
                let result = if ok {
                    g.cache.active_bindings = Some((mode.clone(), keymap));
                    g.cached_bindings_token = Some(cmd_tok);
                    g.active_modal_token = Some(cmd_tok);
                    g.modal_clear_gen = Some(clear_gen);
                    Ok(RpcPayload::BindingsApplied {
                        mode,
                        warnings: Vec::new(),
                    })
                } else {
                    Err(PlatformError::OsError(error.unwrap_or_else(|| {
                        "KDE modal overlay activation failed".to_owned()
                    })))
                };
                out.push(PlatformEvent::RpcResult {
                    token: cmd_tok,
                    result,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::FrameApplied {
            internal_id,
            tx_gen,
            observed_rect,
            restored_hide,
        } => {
            if let Some(handle) = g.handles.handle_for(&internal_id) {
                // Route through `AsyncConfigureTracker` so stale pre-configure rects do NOT trip
                // Brain's `Clamped` circuit breaker (`R1-C3`).
                let Some(cmd) = g.offered(handle, tx_gen) else {
                    return;
                };
                // A compositor can finish unminimizing before the client
                // commits its frame. Neither geometry nor a poll ACK proves it.
                if let Some(hide_gen) = restored_hide.filter(|_| g.fenced && cmd.unhide) {
                    out.push(PlatformEvent::KWinRestored {
                        handle,
                        tx_gen,
                        hide_gen,
                    });
                }
                let immediate = if let Some(kind) = cmd.readback {
                    // Consume the direct reply once, but retain the generation
                    // for subsequent geometry from older, untagged scripts.
                    if let Some(latest) = g.window_commands.get_mut(&handle) {
                        latest.readback = None;
                    }
                    if matches!(kind, DirectReadback::SilentExpiry) {
                        // Only Brain knows whether this move is still applying.
                        // A readback isn't a pointer signal or a new apply outcome.
                        out.push(PlatformEvent::LateConfigureReadback {
                            handle,
                            tx_gen,
                            rect: observed_rect,
                            at: now,
                        });
                        return;
                    }
                    Some((tx_gen, observed_rect))
                } else if g.configure_tracker.is_armed_for(handle, tx_gen) {
                    let tol = g.tolerance_for(handle);
                    g.configure_tracker.observe(handle, observed_rect, tol)
                } else {
                    None
                };
                if let Some((settled_gen, rect)) = immediate {
                    out.push(PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::Applied {
                            handle,
                            tx_gen: settled_gen,
                            observed_rect: rect,
                        },
                        at: now,
                    });
                }
            }
        }
        KWinBridgeEvent::WindowHidden {
            internal_id,
            tx_gen,
        } => {
            if let Some(handle) = g.handles.handle_for(&internal_id) {
                // KWin may have polled a newer show before flushing this batch.
                g.configure_tracker.remove_through(handle, tx_gen);
                out.push(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::Hidden { handle, tx_gen },
                    at: now,
                });
            }
        }
        KWinBridgeEvent::WindowGone {
            internal_id,
            tx_gen,
        } => {
            if let Some(handle) = g.handles.handle_for(&internal_id) {
                if g.offered(handle, tx_gen).is_none() {
                    return;
                }
                g.window_commands.remove(&handle);
                g.configure_tracker.remove(handle);
                out.push(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::WindowGone { handle, tx_gen },
                    at: now,
                });
            }
        }
        KWinBridgeEvent::FocusApplied {
            focus_gen,
            internal_id,
        } => {
            // A retired UUID is not evidence of desktop focus.
            let target = match internal_id {
                Some(id) => {
                    let Some(handle) = g.handles.handle_for(&id) else {
                        return;
                    };
                    Some(handle)
                }
                None => None,
            };
            out.push(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied { focus_gen, target },
                at: now,
            });
        }
        KWinBridgeEvent::CloseResult {
            token,
            closed,
            error,
        } => {
            if let Some((cmd_tok, _)) = g.pending_rpcs.remove(&token) {
                let result = if let Some(err) = error {
                    Err(PlatformError::OsError(err))
                } else {
                    Ok(RpcPayload::CloseDispatched { closed })
                };
                out.push(PlatformEvent::RpcResult {
                    token: cmd_tok,
                    result,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::TitlesResult { token, entries } => {
            if let Some((cmd_tok, _)) = g.pending_rpcs.remove(&token) {
                let mapped = entries
                    .into_iter()
                    .filter_map(|e| g.handles.handle_for(&e.internal_id).map(|h| (h, e.title)))
                    .collect();
                out.push(PlatformEvent::RpcResult {
                    token: cmd_tok,
                    result: Ok(RpcPayload::WindowTitles(mapped)),
                    at: now,
                });
            }
        }
        KWinBridgeEvent::DebugInfoResult { token, info, error } => {
            if let Some((cmd_tok, _)) = g.pending_rpcs.remove(&token) {
                let result = match (info, error) {
                    (Some(text), _) => Ok(RpcPayload::WindowDebugInfo(text)),
                    (None, Some(err)) => Err(PlatformError::OsError(err)),
                    (None, None) => Err(PlatformError::WindowGone),
                };
                out.push(PlatformEvent::RpcResult {
                    token: cmd_tok,
                    result,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::NativeWindowStateResult {
            token,
            changed,
            active,
            error,
        } => {
            if let Some((cmd_tok, _)) = g.pending_rpcs.remove(&token) {
                let result = if let Some(err) = error {
                    Err(PlatformError::OsError(err))
                } else {
                    Ok(RpcPayload::NativeWindowStateApplied { changed, active })
                };
                out.push(PlatformEvent::RpcResult {
                    token: cmd_tok,
                    result,
                    at: now,
                });
            }
        }
        KWinBridgeEvent::RestoreSummary {
            token,
            restored,
            failed,
            releases,
        } => {
            if let Some(pending) = g.pending_restore.remove(&token) {
                let missing = pending
                    .handles
                    .iter()
                    .filter(|handle| {
                        let released = g.handles.uuid_for(**handle).and_then(|id| releases.get(id));
                        !g.fenced || released.is_none() || released != g.last_hide.get(*handle)
                    })
                    .count();
                let failed = failed
                    .max(missing)
                    .max(usize::from(pending.seq > g.offered_through_seq));
                let _ = pending.reply.send(RestoreSummary { restored, failed });
            }
        }
    }
}
