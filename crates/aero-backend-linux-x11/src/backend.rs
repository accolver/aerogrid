//! Single-threaded pure-Rust X11 I/O worker implementing [`PlatformBackend`] (`TDD.md §8.2`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aero_backend_linux_common::LinuxAuxWorker;
use aero_classify::WindowDecision;
use aero_classify::x11::{X11FocusModel, X11GtkFrameExtents, X11StrutPartial, X11WindowType};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, HideMethod,
    MonitorInfo, NativeWindowStateOp, PlatformBackend, PlatformError, PlatformEvent,
    PlatformWindowHandle, Point, RecoveryEntry, Rect, RestoreSummary, RpcPayload,
    RuntimeBackendConfig, SimInstant, VolumeOp, WindowCreationInfo, WindowHideOp, WindowShowMoveOp,
    WorkspaceDesktopSnapshot,
};
use thiserror::Error;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::xproto::{
    Allow, AtomEnum, ButtonIndex, ChangeWindowAttributesAux, ClientMessageEvent,
    ConfigureRequestEvent, ConfigureWindowAux, ConnectionExt as XprotoExt, EventMask, GrabMode,
    GrabStatus, Keycode, MapState, Mapping, ModMask, NotifyDetail, NotifyMode, PropMode, Screen,
    StackMode, Timestamp, Window,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::atoms::{X11Atoms, intern_all_atoms, intern_wm_selection_atom};
use crate::drag::{
    MoveResizeAction, MoveResizeDirection, compute_moveresize_rect, parse_moveresize_direction,
    resolve_initiating_button,
};
use crate::icccm::{
    IcccmFocusResult, InspectedX11Window, ReplayAuthority, WM_STATE_ICONIC, WM_STATE_NORMAL,
    WM_STATE_WITHDRAWN, WindowGrab, WmOwnership, acquire_wm_ownership, apply_icccm_focus,
    clamp_i16, clamp_u16_dim, close_x11_window, establish_lifetime, format_x11_debug_info,
    handle_to_x11_window, inspect_window, is_managed_decision, poll_event_with_seq_before_deadline,
    publish_client_lists, read_gtk_frame_extents, read_lifetime, read_net_wm_state,
    read_proc_start_time, read_window_name, read_window_strut, replace_lifetime, restore_entry,
    send_synthetic_configure_notify, set_net_active_window, set_net_wm_state_atom,
    set_net_wm_state_hidden, set_visibility, set_wm_state,
};
use crate::keymap::{ActiveX11Grabs, X11Keymap, enable_xkb_events};
use crate::monitors::{query_monitors, select_randr_events};

/// Bounded command queue depth between Brain/Coordinator and `aero-x11-worker` (`AGENTS.md §5.2`, `M4`).
const MAX_X11_COMMANDS: usize = 2048;
/// Debounce window coalescing bursty `RandR` hotplug notifications (`TDD.md §8.2`, `H7`).
const RANDR_HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(60);
/// `GloballyActive` `WM_TAKE_FOCUS` confirmation window before fallback (`TDD.md §8.2`, `H3`).
const GLOBALLY_ACTIVE_FOCUS_TIMEOUT: Duration = Duration::from_millis(100);
/// Bounded server-timestamp refresh wait during runtime focus transfers (`H3`).
const RUNTIME_TIMESTAMP_TIMEOUT: Duration = Duration::from_millis(150);
/// 60 Hz trailing-edge `ConfigureWindow` throttle during `_NET_WM_MOVERESIZE` drags (`C4`).
const DRAG_CONFIGURE_THROTTLE: Duration = Duration::from_millis(16);
/// Staleness window preventing a dropped `KeyRelease` from permanently blocking non-repeatable
/// hotkeys (`M2`).
const HELD_KEY_STALE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Errors produced during X11 backend startup or ownership negotiation.
#[derive(Debug, Error)]
pub enum X11Error {
    #[error("failed to connect to X11 display: {0}")]
    Connect(#[from] ConnectError),
    #[error("X11 connection I/O error: {0}")]
    Connection(#[from] ConnectionError),
    #[error("X11 protocol reply error: {0}")]
    Reply(#[from] ReplyError),
    #[error("X11 protocol/ID allocation error: {0}")]
    ReplyOrId(#[from] ReplyOrIdError),
    #[error(
        "another window manager ({0}) is already running on this display (pass --replace to take over)"
    )]
    WmAlreadyRunning(String),
    #[error("refusing --replace against desktop compositor/WM '{0}' without --force (TDD.md §8.1)")]
    RefusedDesktopWmReplace(String),
    #[error("failed to acquire WM_S selection ownership")]
    SelectionAcquireFailed,
    #[error("timed out waiting for previous WM (0x{0:08x}) to exit during --replace")]
    OldWmReplaceTimeout(Window),
    #[error("SubstructureRedirect denied on root window (another WM may be running): {0}")]
    SubstructureRedirectDenied(String),
    #[error("timed out fetching real X server timestamp")]
    TimestampTimeout,
    #[error("failed to initialize X11 worker thread or wakeup pipe: {0}")]
    ThreadSpawn(#[from] std::io::Error),
}

/// Configuration for starting [`X11Backend`].
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct X11Config {
    pub display: Option<String>,
    pub replace: bool,
    pub force_replace_de: bool,
    pub read_only: bool,
    pub use_physical_preset: bool,
    pub initial_keymap: CompiledKeymap,
    /// Shared monotonic clock origin aligned with `DaemonHandle::spawn_with_clock_origin` (`L6`).
    pub clock_origin: Option<Instant>,
}

/// Callback receiving normalized [`PlatformEvent`]s from the X11 I/O worker.
pub type EventSink = Arc<dyn Fn(PlatformEvent) + Send + Sync>;

enum X11Command {
    ShowAndMove {
        ops: Vec<WindowShowMoveOp>,
        lifetimes: BTreeMap<PlatformWindowHandle, [u32; 4]>,
    },
    HideAndFocus {
        lifetime: Option<[u32; 4]>,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    },
    WarpPointer {
        point: Point,
    },
    SetActiveBindings {
        token: CommandToken,
        mode: String,
        keymap: Arc<CompiledKeymap>,
    },
    RequestFullRefresh {
        epoch: u64,
    },
    CloseWindow {
        lifetime: Option<[u32; 4]>,
        token: CommandToken,
        handle: PlatformWindowHandle,
    },
    FetchTitles {
        token: CommandToken,
        handles: Vec<PlatformWindowHandle>,
    },
    DumpDebugInfo {
        token: CommandToken,
        handle: PlatformWindowHandle,
    },
    QueryPointer {
        token: CommandToken,
    },
    SetLoginItem {
        token: CommandToken,
        enabled: bool,
    },
    SetNativeWindowState {
        lifetime: Option<[u32; 4]>,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    },
    UpdateRuntimeConfig(RuntimeBackendConfig),
    SyncEwmhDesktops(WorkspaceDesktopSnapshot),
    ActivateSettingsWindow {
        pid: u32,
    },
    RestoreAndShutdown {
        entries: Vec<RecoveryEntry>,
        reply_tx: mpsc::SyncSender<RestoreSummary>,
    },
}

enum PendingX11Op {
    ShowMove {
        handle: PlatformWindowHandle,
        tx_gen: u64,
    },
    Hide {
        handle: PlatformWindowHandle,
        tx_gen: u64,
    },
}

#[derive(Debug, Clone, Copy)]
struct PendingGloballyActive {
    win: Window,
    focus_gen: u64,
    deadline: Instant,
    emit_focus_applied: bool,
}

#[derive(Debug, Clone)]
struct ActiveX11Drag {
    window: Window,
    direction: MoveResizeDirection,
    initiating_button: u8,
    initiating_mask: u16,
    start_pointer: Point,
    start_visible_rect: Rect,
    start_outer_rect: Rect,
    last_visible_rect: Rect,
    pending_visible_rect: Option<Rect>,
    last_flush_at: Instant,
    next_flush_deadline: Option<Instant>,
}

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
struct TrackedWindow {
    lifetime: [u32; 4],
    last_hide: Option<(u64, &'static str)>,
    last_verified_show: Option<u64>,
    /// Keep the Brain identity for teardown if a partial handoff forces
    /// the native identity to the never-valid zero sentinel.
    quarantined_from: Option<[u32; 4]>,
    window: Window,
    identity: (u32, u64),
    is_floating: bool,
    is_hidden: bool,
    is_minimized: bool,
    /// Sequence numbers of our own `unmap_window` requests awaiting server-generated `UnmapNotify`
    /// (`M5`: prevents earlier client-initiated unmaps from being absorbed by a queued hide!).
    ignore_unmap_seqs: VecDeque<u64>,
    focus_model: X11FocusModel,
    supports_delete: bool,
    gtk_frame_extents: X11GtkFrameExtents,
    last_enforced_outer_rect: Rect,
    last_observed_visible_rect: Rect,
    is_fullscreen: bool,
    last_published_desktop: Option<u32>,
}

/// Startup bundle returned by [`X11Backend::connect_and_start`].
#[derive(Debug)]
pub struct X11StartResult {
    pub backend: Arc<X11Backend>,
    pub monitors: Vec<MonitorInfo>,
    pub adopted_windows: Vec<(WindowCreationInfo, [u32; 4])>,
    pub initial_pointer: Option<Point>,
}

struct AdoptionSnapshot {
    tracked: BTreeMap<Window, TrackedWindow>,
    dock_windows: BTreeSet<Window>,
    dock_struts: BTreeMap<Window, X11StrutPartial>,
    adopted: Vec<(WindowCreationInfo, [u32; 4])>,
    boundary: u64,
}

/// Ownership without adoption, for same-socket takeover before WAL replay.
pub struct X11Claim {
    conn: Arc<RustConnection>,
    screen: Screen,
    atoms: X11Atoms,
    ownership: WmOwnership,
}

impl std::fmt::Debug for X11Claim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X11Claim").finish_non_exhaustive()
    }
}

impl X11Claim {
    pub fn recover(&self, entries: &[RecoveryEntry]) -> RestoreSummary {
        let mut summary = RestoreSummary::default();
        for entry in entries {
            let Some(win) = handle_to_x11_window(entry.handle) else {
                summary.failed += 1;
                continue;
            };
            restore_entry(
                &self.conn,
                &self.atoms,
                win,
                entry,
                &mut summary,
                ReplayAuthority::Claim(&self.ownership),
            );
        }
        summary
    }
}

/// Pure-Rust X11 `PlatformBackend` handle forwarding non-blocking ops to the dedicated X11 worker.
pub struct X11Backend {
    #[cfg(not(unix))]
    conn: Arc<RustConnection>,
    wm_check_win: Window,
    #[cfg(not(unix))]
    wakeup_atom: u32,
    #[cfg(unix)]
    wake_tx: std::os::unix::net::UnixStream,
    wakeup_pending: Arc<AtomicBool>,
    commands: Arc<Mutex<VecDeque<X11Command>>>,
    stopped: Arc<AtomicBool>,
    settings_pid: Arc<OnceLock<Arc<AtomicU32>>>,
    teardown_summary: Arc<Mutex<Option<RestoreSummary>>>,
    worker_done_rx: Mutex<Option<mpsc::Receiver<()>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    aux_worker: LinuxAuxWorker,
}

impl std::fmt::Debug for X11Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X11Backend")
            .field("wm_check_win", &self.wm_check_win)
            .field("stopped", &self.stopped.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl X11Backend {
    /// Connects to X11, acquires ICCCM §2.8 WM ownership, enumerates initial monitors & windows,
    /// installs initial key grabs, and starts the dedicated X11 event worker thread.
    #[allow(clippy::too_many_lines)]
    pub fn connect_and_start(
        cfg: X11Config,
        event_sink: EventSink,
    ) -> Result<X11StartResult, X11Error> {
        let claim = Self::claim(&cfg)?;
        Self::start_claimed(claim, cfg, event_sink)
    }

    pub fn claim(cfg: &X11Config) -> Result<X11Claim, X11Error> {
        let (conn, screen_num) = RustConnection::connect(cfg.display.as_deref())?;
        let conn = Arc::new(conn);
        let screen = conn.setup().roots[screen_num].clone();
        let atoms = intern_all_atoms(conn.as_ref())?;
        let wm_selection_atom = intern_wm_selection_atom(conn.as_ref(), screen_num)?;

        let ownership = acquire_wm_ownership(
            conn.as_ref(),
            &screen,
            &atoms,
            wm_selection_atom,
            cfg.replace,
            cfg.force_replace_de,
        )?;
        Ok(X11Claim {
            conn,
            screen,
            atoms,
            ownership,
        })
    }

    #[allow(clippy::too_many_lines)]
    pub fn start_claimed(
        claim: X11Claim,
        cfg: X11Config,
        event_sink: EventSink,
    ) -> Result<X11StartResult, X11Error> {
        let X11Claim {
            conn,
            screen,
            atoms,
            ownership,
        } = claim;
        let _ = select_randr_events(conn.as_ref(), screen.root);
        let _ = enable_xkb_events(conn.as_ref());

        let live_keymap = X11Keymap::load_live(conn.as_ref());
        let (grabs, init_warnings) = ActiveX11Grabs::apply(
            conn.as_ref(),
            screen.root,
            &live_keymap,
            &cfg.initial_keymap,
            cfg.use_physical_preset,
        );
        for warning in &init_warnings {
            eprintln!("WARN: X11 startup hotkey grab warning: {warning}");
        }

        let AdoptionSnapshot {
            tracked,
            dock_windows,
            dock_struts,
            adopted,
            boundary,
        } = adopt_existing_windows(conn.as_ref(), &screen, &atoms, &ownership)?;

        let strut_list: Vec<X11StrutPartial> = dock_struts.values().copied().collect();
        let monitors = query_monitors(conn.as_ref(), &screen, &atoms, &strut_list);
        let initial_pointer = conn
            .query_pointer(screen.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| Point::new(i32::from(r.root_x), i32::from(r.root_y)));

        #[cfg(unix)]
        let (wake_rx, wake_tx) = {
            let (rx, tx) = std::os::unix::net::UnixStream::pair()?;
            rx.set_nonblocking(true)?;
            tx.set_nonblocking(true)?;
            (rx, tx)
        };

        let commands = Arc::new(Mutex::new(VecDeque::new()));
        let wakeup_pending = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let settings_pid = Arc::new(OnceLock::new());
        let teardown_summary = Arc::new(Mutex::new(None));
        let (done_tx, done_rx) = mpsc::sync_channel(1);

        let started_at = cfg.clock_origin.unwrap_or_else(Instant::now);
        let aux_clock = Arc::new(move || {
            let us = u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
            SimInstant(us)
        });
        let aux_worker = LinuxAuxWorker::spawn(Arc::clone(&event_sink), aux_clock);

        let worker_state = X11Worker {
            boundary,
            conn: Arc::clone(&conn),
            screen,
            atoms,
            ownership,
            use_physical_preset: cfg.use_physical_preset,
            wm_active: !cfg.read_only,
            live_keymap,
            active_keymap: Arc::new(cfg.initial_keymap),
            grabs,
            tracked,
            dock_windows,
            dock_struts,
            cached_monitors: monitors.clone(),
            focused_win: None,
            pending_globally_active: None,
            active_drag: None,
            ewmh_workspace_names: Vec::new(),
            ewmh_current_desktop: 0,
            ewmh_workarea_published: Some(false),
            held_keys: BTreeMap::new(),
            last_warp_seq: 0,
            last_focus_set_seq: 0,
            topology_epoch: 1,
            randr_debounce_deadline: None,
            pending_ops: BTreeMap::new(),
            queued_events: VecDeque::new(),
            deferred_maps: BTreeSet::new(),
            commands: Arc::clone(&commands),
            wakeup_pending: Arc::clone(&wakeup_pending),
            #[cfg(unix)]
            wake_rx,
            stopped: Arc::clone(&stopped),
            settings_pid: Arc::clone(&settings_pid),
            settings_window: None,
            teardown_summary: Arc::clone(&teardown_summary),
            done_tx,
            event_sink,
            started_at,
        };

        let handle = thread::Builder::new()
            .name("aero-x11-worker".to_owned())
            .spawn(move || worker_state.run())?;

        let backend = Arc::new(Self {
            #[cfg(not(unix))]
            conn,
            wm_check_win: ownership.wm_check_win,
            #[cfg(not(unix))]
            wakeup_atom: atoms._AERO_WAKEUP,
            #[cfg(unix)]
            wake_tx,
            wakeup_pending,
            commands,
            stopped,
            settings_pid,
            teardown_summary,
            worker_done_rx: Mutex::new(Some(done_rx)),
            worker: Mutex::new(Some(handle)),
            aux_worker,
        });

        Ok(X11StartResult {
            backend,
            monitors,
            adopted_windows: adopted,
            initial_pointer,
        })
    }

    /// Returns the X11 capability set (`TDD.md §4.1, §8.1`).
    #[must_use]
    pub const fn x11_capabilities() -> BackendCapabilities {
        BackendCapabilities::MODAL_SINGLE_KEYS
            .union(BackendCapabilities::DYNAMIC_HOTKEY_RELOAD)
            .union(BackendCapabilities::POINTER_WARP)
            .union(BackendCapabilities::POINTER_QUERY)
            .union(BackendCapabilities::FOCUS_FOLLOWS_MOUSE)
            .union(BackendCapabilities::NATIVE_FULLSCREEN)
            .union(BackendCapabilities::NATIVE_MINIMIZE)
            .union(BackendCapabilities::WORKSPACE_CLEAN_UNMAP)
            .union(BackendCapabilities::VOLUME_CONTROL)
    }

    /// Joins the X11 worker thread after clean shutdown, strictly bounded by `timeout` (`M4`).
    pub fn shutdown_and_join(&self, timeout: Duration) -> RestoreSummary {
        self.shutdown_and_join_with_entries(&[], timeout)
    }

    /// Runs a single authoritative clean-shutdown restore pass including WAL entries and joins the
    /// X11 worker thread, strictly bounded by `timeout` (`v0.4.0 H3`).
    pub fn shutdown_and_join_with_entries(
        &self,
        entries: &[RecoveryEntry],
        timeout: Duration,
    ) -> RestoreSummary {
        let summary = self.restore_all_windows_blocking(entries, timeout);
        let exited_in_time = self
            .worker_done_rx
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .is_none_or(|rx| {
                matches!(
                    rx.recv_timeout(timeout),
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected)
                )
            });
        if exited_in_time
            && let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
        self.aux_worker.stop();
        summary
    }

    fn enqueue(&self, cmd: X11Command) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.commands.lock() {
            // Coalesce latest EWMH desktop sync and runtime config updates in place (`M4`).
            match &cmd {
                X11Command::SyncEwmhDesktops(_) => {
                    if let Some(slot) = guard
                        .iter_mut()
                        .rev()
                        .find(|c| matches!(c, X11Command::SyncEwmhDesktops(_)))
                    {
                        *slot = cmd;
                        drop(guard);
                        self.wake_worker();
                        return;
                    }
                }
                X11Command::UpdateRuntimeConfig(_) => {
                    if let Some(slot) = guard
                        .iter_mut()
                        .rev()
                        .find(|c| matches!(c, X11Command::UpdateRuntimeConfig(_)))
                    {
                        *slot = cmd;
                        drop(guard);
                        self.wake_worker();
                        return;
                    }
                }
                _ => {}
            }
            if guard.len() >= MAX_X11_COMMANDS {
                // Bounded queue (`AGENTS.md §5.2`, `M4`): evict the oldest coalescable layout/warp
                // command first so causal/shutdown commands are never lost.
                if let Some(pos) = guard.iter().position(|c| {
                    matches!(
                        c,
                        X11Command::WarpPointer { .. }
                            | X11Command::ShowAndMove { .. }
                            | X11Command::SyncEwmhDesktops(_)
                    )
                }) {
                    let _ = guard.remove(pos);
                } else if !matches!(cmd, X11Command::RestoreAndShutdown { .. }) {
                    return;
                }
            }
            guard.push_back(cmd);
        }
        self.wake_worker();
    }

    /// Wakes `aero-x11-worker` without touching the X11 socket on the caller/Brain thread (`M4`).
    fn wake_worker(&self) {
        if self.wakeup_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        #[cfg(unix)]
        {
            use std::io::Write;
            let _ = (&self.wake_tx).write(&[1u8]);
        }
        #[cfg(not(unix))]
        {
            use x11rb::protocol::xproto::ClientMessageData;
            let msg = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: self.wm_check_win,
                type_: self.wakeup_atom,
                data: ClientMessageData::from([0u32; 5]),
            };
            let _ = self
                .conn
                .send_event(false, self.wm_check_win, EventMask::NO_EVENT, msg);
            let _ = self.conn.flush();
        }
    }
}

fn is_settings_window(slot: &OnceLock<Arc<AtomicU32>>, pid: u32) -> bool {
    pid != 0
        && slot
            .get()
            .is_some_and(|editor| editor.load(Ordering::Acquire) == pid)
}

fn is_normal_settings_x11_window(info: &InspectedX11Window) -> bool {
    if info.snapshot.override_redirect || info.snapshot.input_only {
        return false;
    }
    !info.snapshot.window_types.iter().any(|wt| {
        wt.is_ignored_overlay()
            || matches!(
                wt,
                X11WindowType::Utility | X11WindowType::Splash | X11WindowType::Toolbar
            )
    })
}

#[test]
fn settings_exclusion_follows_editor_launch_and_exit() {
    let slot = OnceLock::new();
    assert!(!is_settings_window(&slot, 42));
    let pid = Arc::new(AtomicU32::new(0));
    assert!(slot.set(Arc::clone(&pid)).is_ok());
    assert!(!is_settings_window(&slot, 0));
    pid.store(42, Ordering::Release);
    assert!(is_settings_window(&slot, 42));
    assert!(!is_settings_window(&slot, 43));
    pid.store(0, Ordering::Release);
    assert!(!is_settings_window(&slot, 42));
}

impl PlatformBackend for X11Backend {
    fn set_settings_pid(&self, pid: Arc<AtomicU32>) {
        // Installed once; the editor updates the same atomic across launches.
        let _ = self.settings_pid.set(pid);
    }

    fn capabilities(&self) -> BackendCapabilities {
        Self::x11_capabilities()
    }

    fn dispatch_show_and_move(&self, plan_id: u64, ops: Vec<WindowShowMoveOp>) {
        self.dispatch_show_with_lifetimes(plan_id, ops, Vec::new());
    }

    fn dispatch_show_with_lifetimes(
        &self,
        _plan_id: u64,
        ops: Vec<WindowShowMoveOp>,
        lifetimes: Vec<(PlatformWindowHandle, [u32; 4])>,
    ) {
        self.enqueue(X11Command::ShowAndMove {
            ops,
            lifetimes: lifetimes.into_iter().collect(),
        });
    }

    fn dispatch_hide_and_focus(
        &self,
        plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    ) {
        self.dispatch_hide_with_focus_lifetime(plan_id, hides, focus, None);
    }

    fn dispatch_hide_with_focus_lifetime(
        &self,
        _plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
        lifetime: Option<[u32; 4]>,
    ) {
        self.enqueue(X11Command::HideAndFocus {
            lifetime,
            hides,
            focus,
        });
    }

    fn dispatch_warp_pointer(&self, _plan_id: u64, point: Point) {
        self.enqueue(X11Command::WarpPointer { point });
    }

    fn set_active_bindings_async(
        &self,
        token: CommandToken,
        mode: &str,
        keymap: Arc<CompiledKeymap>,
    ) {
        self.enqueue(X11Command::SetActiveBindings {
            token,
            mode: mode.to_owned(),
            keymap,
        });
    }

    fn request_full_refresh(&self, epoch: u64) {
        self.enqueue(X11Command::RequestFullRefresh { epoch });
    }

    fn close_window_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        _quit_if_last: bool,
    ) {
        self.close_with_lifetime(token, handle, false, None);
    }

    fn close_with_lifetime(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        _quit_if_last: bool,
        lifetime: Option<[u32; 4]>,
    ) {
        self.enqueue(X11Command::CloseWindow {
            lifetime,
            token,
            handle,
        });
    }

    fn fetch_window_titles_async(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>) {
        self.enqueue(X11Command::FetchTitles { token, handles });
    }

    fn dump_window_debug_info_async(&self, token: CommandToken, handle: PlatformWindowHandle) {
        self.enqueue(X11Command::DumpDebugInfo { token, handle });
    }

    fn query_pointer_position_async(&self, token: CommandToken) {
        self.enqueue(X11Command::QueryPointer { token });
    }

    fn adjust_volume_async(&self, token: CommandToken, op: VolumeOp) {
        self.aux_worker.enqueue_volume(token, op);
    }

    fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
        self.enqueue(X11Command::SetLoginItem { token, enabled });
    }

    fn set_native_window_state_async(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
    ) {
        self.set_native_state_with_lifetime(token, handle, op, None);
    }

    fn set_native_state_with_lifetime(
        &self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
        lifetime: Option<[u32; 4]>,
    ) {
        self.enqueue(X11Command::SetNativeWindowState {
            lifetime,
            token,
            handle,
            op,
        });
    }

    fn on_runtime_config_changed(&self, cfg: RuntimeBackendConfig) {
        self.enqueue(X11Command::UpdateRuntimeConfig(cfg));
    }

    fn sync_ewmh_desktops(&self, snapshot: WorkspaceDesktopSnapshot) {
        self.enqueue(X11Command::SyncEwmhDesktops(snapshot));
    }

    fn activate_settings_window(&self, pid: u32, _handle: Option<PlatformWindowHandle>) {
        if pid == 0 {
            return;
        }
        self.enqueue(X11Command::ActivateSettingsWindow { pid });
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        timeout: Duration,
    ) -> RestoreSummary {
        // SelectionClear runs without the final durable entries. Never use
        // its aggregate counts to certify a subsequent nonempty request.
        let cached = || {
            self.teardown_summary
                .lock()
                .ok()
                .and_then(|g| *g)
                .filter(|_| entries.is_empty())
                .unwrap_or(RestoreSummary {
                    restored: 0,
                    failed: entries.len().max(1),
                })
        };
        if self.stopped.load(Ordering::Acquire) {
            return cached();
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.enqueue(X11Command::RestoreAndShutdown {
            entries: entries.to_vec(),
            reply_tx: tx,
        });
        if let Ok(summary) = rx.recv_timeout(timeout) {
            summary
        } else {
            cached()
        }
    }
}

/// RAII guard guaranteeing `ungrab_server` always runs on early return during adoption.
struct ServerGrabGuard<'a> {
    conn: &'a RustConnection,
}

impl Drop for ServerGrabGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.ungrab_server();
        let _ = self.conn.flush();
    }
}

/// RAII guard guaranteeing `AllowEvents(REPLAY_POINTER, time) + flush()` ALWAYS runs after a
/// synchronous `GrabButton(Button1)` click (`TDD.md §8.2`, prevents X11 pointer freeze!).
struct ReplayPointerGuard {
    conn: Arc<RustConnection>,
    time: Timestamp,
}

impl Drop for ReplayPointerGuard {
    fn drop(&mut self) {
        let _ = self.conn.allow_events(Allow::REPLAY_POINTER, self.time);
        let _ = self.conn.flush();
    }
}

fn adopt_existing_windows(
    conn: &RustConnection,
    screen: &Screen,
    atoms: &X11Atoms,
    ownership: &WmOwnership,
) -> Result<AdoptionSnapshot, X11Error> {
    let wm_check_win = ownership.wm_check_win;
    let seed = random_lifetime().map_err(|_| X11Error::SelectionAcquireFailed)?;
    conn.grab_server()?.check()?;
    let grab_guard = ServerGrabGuard { conn };
    if conn
        .get_selection_owner(ownership.wm_selection_atom)?
        .reply()?
        .owner
        != wm_check_win
    {
        return Err(X11Error::SelectionAcquireFailed);
    }

    let query = conn.query_tree(screen.root)?;
    let boundary = query.sequence_number();
    let tree = query.reply()?;
    let mut tracked = BTreeMap::new();
    let mut dock_windows = BTreeSet::new();
    let mut dock_struts = BTreeMap::new();
    let mut adopted = Vec::new();

    for win in tree.children {
        if win == wm_check_win {
            continue;
        }
        let Ok(info) = inspect_window(conn, screen, atoms, win) else {
            continue;
        };
        let is_dock = info.snapshot.window_types.contains(&X11WindowType::Dock);
        if is_dock || info.strut.is_some() {
            dock_windows.insert(win);
            // Only record active struts for currently viewable docks (`v0.4.0 M2`).
            if info.map_state == MapState::VIEWABLE
                && let Some(strut) = info.strut
            {
                dock_struts.insert(win, strut);
            }
            // ALWAYS select `PROPERTY_CHANGE` on docks even if strut is set after map (`H7`)!
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            );
        }
        if !is_managed_decision(info.classification.base_decision) {
            continue;
        }
        let marker = if info.map_state == MapState::VIEWABLE {
            establish_lifetime(conn, atoms, win, lifetime_words(seed ^ u128::from(win)))
        } else if info.wm_state_code == Some(WM_STATE_ICONIC)
            && read_net_wm_state(conn, win, atoms).hidden
        {
            // Never mint ownership for an unrelated iconic client.
            read_lifetime(conn, atoms, win).ok().flatten()
        } else {
            None
        };
        let Some(lifetime) = marker else {
            continue;
        };
        let (tw, creation) = register_inspected_window(conn, atoms, &info, true, false, lifetime);
        tracked.insert(win, tw);
        adopted.push((creation, lifetime));
    }

    let client_list: Vec<Window> = tracked.keys().copied().collect();
    publish_client_lists(conn, screen.root, atoms, &client_list);
    drop(grab_guard);
    for (creation, _) in &mut adopted {
        creation.process_start_time = read_proc_start_time(creation.pid).unwrap_or(0);
        if let Some(t) = handle_to_x11_window(creation.handle).and_then(|win| tracked.get_mut(&win))
        {
            t.identity.1 = creation.process_start_time;
        }
    }
    Ok(AdoptionSnapshot {
        tracked,
        dock_windows,
        dock_struts,
        adopted,
        boundary,
    })
}

fn random_lifetime() -> Result<u128, getrandom::Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(u128::from_le_bytes(bytes))
}

fn lifetime_words(value: u128) -> [u32; 4] {
    let bytes = value.to_le_bytes();
    std::array::from_fn(|i| u32::from_le_bytes(std::array::from_fn(|j| bytes[4 * i + j])))
}

/// Called under the verified server grab. Invalidate the worker's old
/// authority before the first fallible unmap: an ambiguous reply must not
/// let a queued plan guess which epoch now owns the window.
fn commit_minimize(
    conn: &RustConnection,
    atoms: &X11Atoms,
    tracked: &mut TrackedWindow,
    fresh: [u32; 4],
) -> Result<(), PlatformError> {
    let win = tracked.window;
    let map_state = || {
        conn.get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|a| a.map_state)
            .ok_or(PlatformError::WindowGone)
    };
    let mapped = map_state()? != MapState::UNMAPPED;
    set_visibility(conn, atoms, win, true).ok_or(PlatformError::WindowGone)?;
    tracked.quarantined_from = Some(std::mem::take(&mut tracked.lifetime));
    tracked.is_hidden = false;
    tracked.is_minimized = true;
    if mapped {
        let cookie = conn
            .unmap_window(win)
            .map_err(|_| PlatformError::WindowGone)?;
        tracked
            .ignore_unmap_seqs
            .push_back(cookie.sequence_number());
        cookie.check().map_err(|_| PlatformError::WindowGone)?;
    }
    if map_state()? != MapState::UNMAPPED {
        return Err(PlatformError::OsError("X11 minimize not confirmed".into()));
    }
    tracked.lifetime = replace_lifetime(conn, atoms, win, fresh)
        .ok_or_else(|| PlatformError::OsError("X11 minimize marker not confirmed".into()))?;
    tracked.quarantined_from = None;
    Ok(())
}

#[test]
fn x11_withdraw_before_adoption_cancels_only_the_deferred_map() {
    use x11rb::protocol::xproto::{UNMAP_NOTIFY_EVENT, UnmapNotifyEvent};
    let mut deferred = BTreeSet::from([42, 43]);
    for synthetic in [false, true] {
        let event = Event::UnmapNotify(UnmapNotifyEvent {
            response_type: UNMAP_NOTIFY_EVENT | if synthetic { 0x80 } else { 0 },
            sequence: 9,
            event: 1,
            window: 42,
            from_configure: false,
        });
        assert!(X11Worker::before_adoption(&mut deferred, &event, 9, 10));
        assert_eq!(deferred.contains(&42), !synthetic);
        assert!(deferred.contains(&43));
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn x11_failed_marker_replacement_quarantines_after_unmap() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};

    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Server(
        Command::new("Xvfb")
            .args(["-displayfd", "1", "-nolisten", "tcp", "-noreset"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("{e}")),
    );
    let pipe = server
        .0
        .stdout
        .take()
        .unwrap_or_else(|| panic!("missing display pipe"));
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut display = String::from(":");
        if BufReader::new(pipe)
            .read_line(&mut display)
            .is_ok_and(|n| n > 0)
        {
            let _ = tx.send(display);
        }
    });
    let display = rx
        .recv_timeout(Duration::from_secs(3))
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(reader.join().is_ok());
    let (conn, screen) =
        RustConnection::connect(Some(display.trim())).unwrap_or_else(|e| panic!("{e}"));
    let screen = &conn.setup().roots[screen];
    let mut atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = conn.generate_id().unwrap_or_else(|e| panic!("{e}"));
    assert!(
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            screen.root,
            0,
            0,
            300,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
        )
        .is_ok()
    );
    assert!(conn.map_window(win).is_ok_and(|c| c.check().is_ok()));
    let info = inspect_window(&conn, screen, &atoms, win).unwrap_or_else(|e| panic!("{e}"));
    let old = [1; 4];
    assert_eq!(establish_lifetime(&conn, &atoms, win, old), Some(old));
    let (mut tracked, _) = register_inspected_window(&conn, &atoms, &info, false, true, old);
    let _guard =
        WindowGrab::verified(&conn, &atoms, win, old).unwrap_or_else(|| panic!("grab failed"));
    // Force real BadAtom replies for both ChangeProperty and its readback.
    let property = atoms._AEROGRID_WINDOW_LIFETIME;
    atoms._AEROGRID_WINDOW_LIFETIME = x11rb::NONE;
    assert!(commit_minimize(&conn, &atoms, &mut tracked, [2; 4]).is_err());
    atoms._AEROGRID_WINDOW_LIFETIME = property;
    assert_eq!(read_lifetime(&conn, &atoms, win), Ok(Some(old)));
    assert_eq!(tracked.quarantined_from, Some(old));
    assert_eq!(tracked.lifetime, [0; 4]);
    assert!(
        conn.get_window_attributes(win)
            .is_ok_and(|c| c.reply().is_ok_and(|a| a.map_state == MapState::UNMAPPED))
    );
}

fn register_inspected_window(
    conn: &RustConnection,
    atoms: &X11Atoms,
    info: &InspectedX11Window,
    is_unfocused_grab: bool,
    force_visible: bool,
    lifetime: [u32; 4],
) -> (TrackedWindow, WindowCreationInfo) {
    // CRITICAL (`TDD.md §8.2`): NEVER select `STRUCTURE_NOTIFY` on client windows (root already
    // selects `SUBSTRUCTURE_NOTIFY`), preventing duplicate `UnmapNotify` deliveries!
    let client_mask =
        EventMask::PROPERTY_CHANGE | EventMask::ENTER_WINDOW | EventMask::FOCUS_CHANGE;
    let _ = conn.change_window_attributes(
        info.window,
        &ChangeWindowAttributesAux::new().event_mask(client_mask),
    );
    if is_unfocused_grab {
        grab_click_to_focus(conn, info.window);
    }
    if force_visible || info.map_state == MapState::VIEWABLE {
        set_wm_state(conn, atoms, info.window, WM_STATE_NORMAL);
        set_net_wm_state_hidden(conn, atoms, info.window, false);
    }

    let is_floating = info.classification.base_decision == WindowDecision::Float;
    let is_minimized = !force_visible && info.map_state != MapState::VIEWABLE;
    // Hydrate process metadata only after releasing the server grab.
    let process_start_time = 0;
    let tracked = TrackedWindow {
        lifetime,
        last_hide: None,
        last_verified_show: None,
        quarantined_from: None,
        window: info.window,
        identity: (info.pid, process_start_time),
        is_floating,
        is_hidden: false,
        is_minimized,
        ignore_unmap_seqs: VecDeque::new(),
        focus_model: info.classification.focus_model,
        supports_delete: info.snapshot.supports_wm_delete_window,
        gtk_frame_extents: info.snapshot.gtk_frame_extents,
        last_enforced_outer_rect: info.outer_rect,
        last_observed_visible_rect: info.visible_rect,
        is_fullscreen: info.classification.is_fullscreen,
        last_published_desktop: None,
    };
    let creation = WindowCreationInfo {
        handle: PlatformWindowHandle(u64::from(info.window)),
        pid: info.pid,
        process_start_time,
        app_id: info.app_id.clone(),
        app_name: info.app_name.clone(),
        title: info.title.clone(),
        frame: info.visible_rect,
        is_rule_float: false,
        is_floating_default: is_floating,
        is_native_fullscreen: info.classification.is_fullscreen,
        is_minimized,
        is_app_hidden: false,
        is_xwayland: false,
    };
    (tracked, creation)
}

fn grab_click_to_focus(conn: &RustConnection, win: Window) {
    let _ = conn.grab_button(
        false,
        win,
        EventMask::BUTTON_PRESS,
        GrabMode::SYNC,
        GrabMode::ASYNC,
        x11rb::NONE,
        x11rb::NONE,
        ButtonIndex::M1,
        ModMask::ANY,
    );
}

fn ungrab_click_to_focus(conn: &RustConnection, win: Window) {
    let _ = conn.ungrab_button(ButtonIndex::M1, win, ModMask::ANY);
}

struct X11Worker {
    boundary: u64,
    conn: Arc<RustConnection>,
    screen: Screen,
    atoms: X11Atoms,
    ownership: WmOwnership,
    use_physical_preset: bool,
    wm_active: bool,
    live_keymap: X11Keymap,
    active_keymap: Arc<CompiledKeymap>,
    grabs: ActiveX11Grabs,
    tracked: BTreeMap<Window, TrackedWindow>,
    dock_windows: BTreeSet<Window>,
    dock_struts: BTreeMap<Window, X11StrutPartial>,
    cached_monitors: Vec<MonitorInfo>,
    focused_win: Option<Window>,
    pending_globally_active: Option<PendingGloballyActive>,
    active_drag: Option<ActiveX11Drag>,
    ewmh_workspace_names: Vec<String>,
    ewmh_current_desktop: u32,
    ewmh_workarea_published: Option<bool>,
    held_keys: BTreeMap<Keycode, Instant>,
    last_warp_seq: u64,
    last_focus_set_seq: u64,
    topology_epoch: u64,
    randr_debounce_deadline: Option<Instant>,
    pending_ops: BTreeMap<u64, PendingX11Op>,
    queued_events: VecDeque<(Event, u64)>,
    // One pending map per XID, never one allocation per repeated request.
    deferred_maps: BTreeSet<Window>,
    commands: Arc<Mutex<VecDeque<X11Command>>>,
    wakeup_pending: Arc<AtomicBool>,
    #[cfg(unix)]
    wake_rx: std::os::unix::net::UnixStream,
    stopped: Arc<AtomicBool>,
    settings_pid: Arc<OnceLock<Arc<AtomicU32>>>,
    settings_window: Option<(Window, u32)>,
    teardown_summary: Arc<Mutex<Option<RestoreSummary>>>,
    done_tx: mpsc::SyncSender<()>,
    event_sink: EventSink,
    started_at: Instant,
}

impl X11Worker {
    fn now_sim(&self) -> SimInstant {
        let us = u64::try_from(self.started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
        SimInstant(us)
    }

    fn emit(&self, event: PlatformEvent) {
        (self.event_sink)(event);
    }

    fn advance_timestamp(&mut self, ts: Timestamp) {
        if ts != x11rb::CURRENT_TIME {
            let cur = self.ownership.last_timestamp;
            // Wrap-safe 32-bit signed modular delta handles X11 49.7-day timestamp rollover (`H3`).
            let delta = i32::from_ne_bytes(ts.wrapping_sub(cur).to_ne_bytes());
            if cur == 0 || delta > 0 {
                self.ownership.last_timestamp = ts;
            }
        }
    }

    fn fresh_timestamp(&self) -> Timestamp {
        self.ownership.last_timestamp.max(1)
    }

    /// Fetches a guaranteed-current X server timestamp via zero-length `PropertyNotify` on
    /// `wm_check_win`, queuing any unrelated X11 events so zero events are ever lost (`H3`).
    fn fetch_live_timestamp(&mut self) -> Timestamp {
        if self
            .conn
            .change_property8(
                x11rb::protocol::xproto::PropMode::APPEND,
                self.ownership.wm_check_win,
                self.atoms._AERO_TIMESTAMP,
                AtomEnum::STRING,
                &[],
            )
            .is_err()
            || self.conn.flush().is_err()
        {
            return self.fresh_timestamp();
        }
        let deadline = Instant::now() + RUNTIME_TIMESTAMP_TIMEOUT;
        while let Ok(Some((ev, seq))) =
            poll_event_with_seq_before_deadline(self.conn.as_ref(), deadline)
        {
            if let Event::PropertyNotify(ref pn) = ev
                && pn.window == self.ownership.wm_check_win
                && pn.atom == self.atoms._AERO_TIMESTAMP
            {
                self.advance_timestamp(pn.time);
                return self.fresh_timestamp();
            }
            self.queued_events.push_back((ev, seq));
        }
        self.fresh_timestamp()
    }

    fn run(mut self) {
        'main: loop {
            // 1. Drain queued + pending X11 events FIRST (`M5`: client UnmapNotify before HideAndFocus).
            loop {
                let next_ev = if let Some(pair) = self.queued_events.pop_front() {
                    Some(pair)
                } else {
                    match self.conn.poll_for_event_with_sequence() {
                        Ok(Some(pair)) => Some(pair),
                        Ok(None) => None,
                        Err(_) => {
                            self.stopped.store(true, Ordering::Release);
                            self.emit(PlatformEvent::ShutdownRequested);
                            break 'main;
                        }
                    }
                };
                let Some((event, seq)) = next_ev else {
                    if let Some(win) = self.deferred_maps.pop_first() {
                        self.handle_map_request(win);
                        continue;
                    }
                    break;
                };
                self.prune_acked_pending(seq);
                if self.handle_event(event, seq) {
                    break 'main;
                }
            }

            // 2. Drain Brain/Coordinator commands after clearing wakeup flag (`SeqCst` lost-wakeup-free).
            self.clear_wakeup_signal();
            if self.drain_commands() {
                break 'main;
            }

            // 3. Process expired timers (RandR 60ms debounce + GloballyActive 100ms fallback).
            self.process_timers();

            // 4. Re-check queues before blocking in `poll` (`.reply()` inside commands may buffer events).
            if !self.queued_events.is_empty() || self.has_pending_commands() {
                continue;
            }
            match self.conn.poll_for_event_with_sequence() {
                Ok(Some(pair)) => {
                    self.queued_events.push_back(pair);
                    continue;
                }
                Ok(None) => {}
                Err(_) => {
                    self.stopped.store(true, Ordering::Release);
                    self.emit(PlatformEvent::ShutdownRequested);
                    break 'main;
                }
            }

            // 5. Block cleanly until X11 traffic, wakeup pipe byte, or next timer expires.
            match self.wait_for_io_or_timer() {
                Ok(Some(pair)) => self.queued_events.push_back(pair),
                Ok(None) => {}
                Err(()) => {
                    self.stopped.store(true, Ordering::Release);
                    self.emit(PlatformEvent::ShutdownRequested);
                    break 'main;
                }
            }
        }
        self.stopped.store(true, Ordering::Release);
        let _ = self.done_tx.try_send(());
    }

    fn clear_wakeup_signal(&self) {
        #[cfg(unix)]
        {
            use std::io::Read;
            let mut sink = [0u8; 64];
            loop {
                match (&self.wake_rx).read(&mut sink) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
        self.wakeup_pending.store(false, Ordering::SeqCst);
    }

    fn has_pending_commands(&self) -> bool {
        self.commands.lock().is_ok_and(|g| !g.is_empty())
    }

    fn has_queued_set_active_bindings(&self) -> bool {
        self.commands.lock().is_ok_and(|g| {
            g.iter()
                .any(|c| matches!(c, X11Command::SetActiveBindings { .. }))
        })
    }

    fn next_timer_timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;
        for cand in [
            self.randr_debounce_deadline,
            self.pending_globally_active.map(|p| p.deadline),
            self.active_drag
                .as_ref()
                .and_then(|d| d.next_flush_deadline),
        ]
        .into_iter()
        .flatten()
        {
            earliest = Some(earliest.map_or(cand, |e| e.min(cand)));
        }
        earliest.map(|t| t.saturating_duration_since(now))
    }

    fn wait_for_io_or_timer(&self) -> Result<Option<(Event, u64)>, ()> {
        let timeout = self.next_timer_timeout();
        #[cfg(unix)]
        {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};

            let ts = timeout.map(|d| {
                Timespec::try_from(d).unwrap_or(Timespec {
                    tv_sec: 1,
                    tv_nsec: 0,
                })
            });
            let mut fds = [
                PollFd::new(self.conn.stream(), PollFlags::IN),
                PollFd::new(&self.wake_rx, PollFlags::IN),
            ];
            match poll(&mut fds, ts.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => Ok(None),
                Err(_) => Err(()),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = timeout;
            self.conn
                .wait_for_event_with_sequence()
                .map(Some)
                .map_err(|_| ())
        }
    }

    fn process_timers(&mut self) {
        let now = Instant::now();
        if let Some(deadline) = self.randr_debounce_deadline
            && now >= deadline
        {
            self.randr_debounce_deadline = None;
            self.topology_epoch = self.topology_epoch.saturating_add(1);
            let epoch = self.topology_epoch;
            self.refresh_monitors_and_emit(epoch);
        }
        if let Some(pending) = self.pending_globally_active
            && now >= pending.deadline
        {
            self.pending_globally_active = None;
            // Re-arm passive click-to-focus on the declining `GloballyActive` window (`H5`).
            if self.tracked.contains_key(&pending.win) {
                grab_click_to_focus(self.conn.as_ref(), pending.win);
            }
            // Client declined `WM_TAKE_FOCUS` within 100 ms -> park focus on `wm_check_win` (`H3`).
            let ts = self.fetch_live_timestamp();
            let applied = apply_icccm_focus(
                self.conn.as_ref(),
                self.screen.root,
                &self.atoms,
                self.ownership.wm_check_win,
                None,
                ts,
                true,
            );
            if let Some(seq) = applied.request_seq {
                self.last_focus_set_seq = self.last_focus_set_seq.max(seq);
            }
            let _ = self.conn.flush();
            self.focused_win = None;
            if pending.emit_focus_applied {
                self.emit(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::FocusApplied {
                        focus_gen: pending.focus_gen,
                        target: None,
                    },
                    at: self.now_sim(),
                });
            }
        }
        if self
            .active_drag
            .as_ref()
            .and_then(|d| d.next_flush_deadline)
            .is_some_and(|dl| now >= dl)
        {
            self.flush_pending_drag_configure(now);
        }
    }

    fn prune_acked_pending(&mut self, current_seq: u64) {
        let stale: Vec<u64> = self
            .pending_ops
            .keys()
            .copied()
            .take_while(|&s| s < current_seq)
            .collect();
        for seq in stale {
            self.pending_ops.remove(&seq);
        }
    }

    fn drain_commands(&mut self) -> bool {
        loop {
            let next = self.commands.lock().ok().and_then(|mut g| g.pop_front());
            let Some(cmd) = next else {
                return false;
            };
            if self.execute_command(cmd) {
                return true;
            }
        }
    }

    fn execute_command(&mut self, cmd: X11Command) -> bool {
        match cmd {
            X11Command::ShowAndMove { ops, lifetimes } => {
                self.handle_show_and_move(ops, &lifetimes);
            }
            X11Command::HideAndFocus {
                lifetime,
                hides,
                focus,
            } => {
                self.handle_hide_and_focus(hides, focus, lifetime);
            }
            X11Command::WarpPointer { point } => self.handle_warp_pointer(point),
            X11Command::SetActiveBindings {
                token,
                mode,
                keymap,
            } => {
                self.active_keymap = Arc::clone(&keymap);
                self.held_keys.clear();
                let (grabs, warnings) = ActiveX11Grabs::apply(
                    self.conn.as_ref(),
                    self.screen.root,
                    &self.live_keymap,
                    keymap.as_ref(),
                    self.use_physical_preset,
                );
                self.grabs = grabs;
                self.emit(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::BindingsApplied { mode, warnings }),
                    at: self.now_sim(),
                });
            }
            X11Command::RequestFullRefresh { epoch } => {
                self.refresh_monitors_and_emit(epoch);
            }
            X11Command::CloseWindow {
                lifetime,
                token,
                handle,
            } => self.handle_close_window(token, handle, lifetime),
            X11Command::FetchTitles { token, handles } => self.handle_fetch_titles(token, handles),
            X11Command::DumpDebugInfo { token, handle } => {
                self.handle_dump_debug_info(token, handle);
            }
            X11Command::QueryPointer { token } => self.handle_query_pointer(token),
            X11Command::SetLoginItem { token, enabled } => {
                // Standalone X11 uses `/usr/share/xsessions/aerogrid.desktop` (`TDD.md §8.1`).
                self.emit(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::LoginItemUpdated { enabled }),
                    at: self.now_sim(),
                });
            }
            X11Command::SetNativeWindowState {
                lifetime,
                token,
                handle,
                op,
            } => {
                self.handle_set_native_window_state(token, handle, op, lifetime);
            }
            X11Command::UpdateRuntimeConfig(cfg) => {
                self.handle_update_runtime_config(cfg);
            }
            X11Command::SyncEwmhDesktops(snapshot) => {
                self.handle_sync_ewmh_desktops(&snapshot);
            }
            X11Command::ActivateSettingsWindow { pid } => {
                self.handle_activate_settings_window(pid);
            }
            X11Command::RestoreAndShutdown { entries, reply_tx } => {
                let summary = self.restore_hidden_and_teardown(&entries, false);
                if let Ok(mut g) = self.teardown_summary.lock() {
                    *g = Some(summary);
                }
                self.stopped.store(true, Ordering::Release);
                let _ = reply_tx.send(summary);
                return true;
            }
        }
        false
    }

    fn handle_update_runtime_config(&mut self, cfg: RuntimeBackendConfig) {
        let changed = self.use_physical_preset != cfg.use_physical_preset;
        self.use_physical_preset = cfg.use_physical_preset;
        self.wm_active = cfg.wm_active;
        if !self.wm_active && self.active_drag.is_some() {
            self.cancel_active_drag(true, false);
        }
        // Re-apply active grabs ONLY if `use_physical_preset` changed, bindings are active,
        // and no `SetActiveBindings` is already queued right behind us (`H4`).
        if changed
            && !self.active_keymap.bindings.is_empty()
            && !self.has_queued_set_active_bindings()
        {
            self.held_keys.clear();
            let (grabs, warnings) = ActiveX11Grabs::apply(
                self.conn.as_ref(),
                self.screen.root,
                &self.live_keymap,
                self.active_keymap.as_ref(),
                self.use_physical_preset,
            );
            self.grabs = grabs;
            for warning in &warnings {
                eprintln!("WARN: X11 hotkey grab warning after config update: {warning}");
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_show_and_move(
        &mut self,
        ops: Vec<WindowShowMoveOp>,
        lifetimes: &BTreeMap<PlatformWindowHandle, [u32; 4]>,
    ) {
        let now = self.now_sim();
        for op in ops {
            let Some(win) = handle_to_x11_window(op.handle) else {
                self.emit(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::WindowGone {
                        handle: op.handle,
                        tx_gen: op.tx_gen,
                    },
                    at: now,
                });
                continue;
            };
            let Some(tracked) = self.tracked.get_mut(&win) else {
                self.emit(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::WindowGone {
                        handle: op.handle,
                        tx_gen: op.tx_gen,
                    },
                    at: now,
                });
                continue;
            };
            let lifetime = tracked.lifetime;
            if lifetimes.get(&op.handle) != Some(&lifetime) {
                continue;
            }
            let conn = Arc::clone(&self.conn);
            let Some(guard) = WindowGrab::verified(&conn, &self.atoms, win, lifetime) else {
                continue;
            };
            // Always update `is_floating` even if skipping configure during an active drag (`M3`).
            tracked.is_floating = op.is_floating;
            let needs_remap = op.unhide || tracked.is_hidden || tracked.is_minimized;
            if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
                if tracked.is_hidden || tracked.is_minimized {
                    self.cancel_active_drag(false, false);
                } else {
                    let observed_rect = tracked.last_observed_visible_rect;
                    let (pid, start) = tracked.identity;
                    let verified = op.unhide
                        && self
                            .conn
                            .get_window_attributes(win)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .is_some_and(|a| a.map_state == MapState::VIEWABLE);
                    drop(guard);
                    if verified {
                        tracked.last_verified_show = Some(op.tx_gen);
                        self.emit(PlatformEvent::X11Viewable {
                            lifetime: Some(lifetime),
                            handle: op.handle,
                            tx_gen: op.tx_gen,
                            topology_epoch: op.topology_epoch,
                            pid,
                            start,
                        });
                    }
                    self.emit(PlatformEvent::ApplyOutcome {
                        outcome: ApplyOutcome::Applied {
                            handle: op.handle,
                            tx_gen: op.tx_gen,
                            observed_rect,
                        },
                        at: now,
                    });
                    continue;
                }
            }
            let Some(tracked) = self.tracked.get_mut(&win) else {
                continue;
            };

            // Skip `_GTK_FRAME_EXTENTS` expansion and raise `ABOVE` for `NativeFullscreen` (`C1`).
            let (ox, oy, ow, oh) = if tracked.is_fullscreen {
                (
                    op.target_rect.x,
                    op.target_rect.y,
                    u32::from(clamp_u16_dim(op.target_rect.width)),
                    u32::from(clamp_u16_dim(op.target_rect.height)),
                )
            } else {
                tracked.gtk_frame_extents.expand_visible_rect(
                    op.target_rect.x,
                    op.target_rect.y,
                    op.target_rect.width,
                    op.target_rect.height,
                )
            };
            let mut aux = ConfigureWindowAux::new()
                .x(ox)
                .y(oy)
                .width(ow)
                .height(oh)
                .border_width(0);
            if tracked.is_fullscreen {
                aux = aux.stack_mode(StackMode::ABOVE);
            }
            if let Ok(cookie) = self.conn.configure_window(win, &aux) {
                self.pending_ops.insert(
                    cookie.sequence_number(),
                    PendingX11Op::ShowMove {
                        handle: op.handle,
                        tx_gen: op.tx_gen,
                    },
                );
            }
            if needs_remap {
                tracked.is_hidden = false;
                tracked.is_minimized = false;
                if set_visibility(&conn, &self.atoms, win, false).is_none() {
                    tracked.is_hidden = true;
                    continue;
                }
                set_net_wm_state_atom(
                    self.conn.as_ref(),
                    &self.atoms,
                    win,
                    self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                    false,
                );
                if !crate::icccm::map_and_verify(&self.conn, win) {
                    tracked.is_hidden = true;
                    continue;
                }
            }
            tracked.last_enforced_outer_rect = Rect::new(
                ox,
                oy,
                i32::try_from(ow).unwrap_or(op.target_rect.width),
                i32::try_from(oh).unwrap_or(op.target_rect.height),
            );
            tracked.last_observed_visible_rect = op.target_rect;
            drop(guard);
            if needs_remap {
                tracked.last_verified_show = Some(op.tx_gen);
                let (pid, start) = tracked.identity;
                self.emit(PlatformEvent::X11Viewable {
                    lifetime: Some(lifetime),
                    handle: op.handle,
                    tx_gen: op.tx_gen,
                    topology_epoch: op.topology_epoch,
                    pid,
                    start,
                });
            }
            self.emit(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Applied {
                    handle: op.handle,
                    tx_gen: op.tx_gen,
                    observed_rect: op.target_rect,
                },
                at: now,
            });
        }
        let _ = self.conn.flush();
    }

    fn current_focus_op(
        &self,
        focus: Option<FocusOp>,
        lifetime: Option<[u32; 4]>,
    ) -> Option<FocusOp> {
        focus.filter(|f| {
            f.target.is_none_or(|h| {
                handle_to_x11_window(h)
                    .and_then(|w| self.tracked.get(&w))
                    .is_some_and(|t| {
                        Some(t.lifetime) == lifetime && !t.is_minimized && !t.is_hidden
                    })
            })
        })
    }

    fn hides_focused_client(&self, hides: &[WindowHideOp]) -> bool {
        self.focused_win.is_some_and(|win| {
            self.tracked.get(&win).is_some_and(|t| {
                hides.iter().any(|h| {
                    handle_to_x11_window(h.handle) == Some(win)
                        && h.method == HideMethod::X11UnmapMarked(t.lifetime)
                }) && read_lifetime(&self.conn, &self.atoms, win) == Ok(Some(t.lifetime))
            })
        })
    }

    fn handle_hide_and_focus(
        &mut self,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
        lifetime: Option<[u32; 4]>,
    ) {
        let focus = self.current_focus_op(focus, lifetime);
        let now = self.now_sim();
        let hiding_focused = self.hides_focused_client(&hides);

        // CRITICAL (`TDD.md §8.2`): ALWAYS transfer focus BEFORE unmapping any outgoing focused
        // window so X11 never runs a revert-to-pointer focus storm!
        let mut immediate_focus = None;
        if let Some(focus_op) = focus {
            self.clear_pending_globally_active(None);
            let target_win = focus_op.target.and_then(handle_to_x11_window);
            match self.transfer_focus_to_window(target_win, focus_op.raise, None, hiding_focused) {
                Some(IcccmFocusResult::PendingGloballyActive(win)) => {
                    self.pending_globally_active = Some(PendingGloballyActive {
                        win,
                        focus_gen: focus_op.focus_gen,
                        deadline: Instant::now() + GLOBALLY_ACTIVE_FOCUS_TIMEOUT,
                        emit_focus_applied: true,
                    });
                }
                Some(IcccmFocusResult::Immediate(_)) => immediate_focus = Some(focus_op),
                None if hiding_focused => {
                    let _ = self.transfer_focus_to_window(None, false, None, true);
                }
                None => {}
            }
        } else if hiding_focused {
            self.clear_pending_globally_active(None);
            let _ = self.transfer_focus_to_window(None, false, None, true);
        }

        for hide in hides {
            self.apply_hide(&hide, now);
        }

        if let Some(focus_op) = immediate_focus {
            self.emit(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied {
                    focus_gen: focus_op.focus_gen,
                    target: focus_op.target,
                },
                at: now,
            });
        }
        let _ = self.conn.flush();
    }

    fn apply_hide(&mut self, hide: &WindowHideOp, now: SimInstant) {
        let Some(win) = handle_to_x11_window(hide.handle) else {
            return;
        };
        let HideMethod::X11UnmapMarked(expected) = hide.method else {
            return;
        };
        let Some(target) = self
            .tracked
            .get_mut(&win)
            .filter(|t| t.lifetime == expected)
        else {
            return;
        };
        target.last_hide = Some((hide.tx_gen, "unverified"));
        let conn = Arc::clone(&self.conn);
        let Some(guard) = WindowGrab::verified(&conn, &self.atoms, win, expected) else {
            return;
        };
        if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
            self.cancel_active_drag(false, false);
        }
        let Some(tracked) = self.tracked.get_mut(&win) else {
            return;
        };
        if tracked.is_hidden {
            tracked.last_hide = Some((hide.tx_gen, "already-hidden"));
        } else {
            let was_minimized = tracked.is_minimized;
            tracked.last_hide = Some((hide.tx_gen, "property-failed"));
            if set_visibility(&conn, &self.atoms, win, true).is_none() {
                return;
            }
            // Only call `unmap_window` + push `ignore_unmap_seqs` if window is currently mapped
            // (`!was_minimized`), preventing orphaned seqs on already-unmapped windows (`C2`).
            if !was_minimized {
                tracked.last_hide = Some((hide.tx_gen, "unmap-failed"));
                if let Ok(cookie) = self.conn.unmap_window(win) {
                    let unmap_seq = cookie.sequence_number();
                    if cookie.check().is_err() {
                        return;
                    }
                    tracked.ignore_unmap_seqs.push_back(unmap_seq);
                    self.pending_ops.insert(
                        unmap_seq,
                        PendingX11Op::Hide {
                            handle: hide.handle,
                            tx_gen: hide.tx_gen,
                        },
                    );
                } else {
                    return;
                }
            }
            tracked.last_hide = Some((
                hide.tx_gen,
                if was_minimized {
                    "minimized"
                } else {
                    "unmapped"
                },
            ));
            tracked.is_hidden = true;
            tracked.is_minimized = false;
        }
        drop(guard);
        self.emit(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::Hidden {
                handle: hide.handle,
                tx_gen: hide.tx_gen,
            },
            at: now,
        });
    }

    fn clear_pending_globally_active(&mut self, target: Option<PlatformWindowHandle>) {
        if let Some(pending) = self.pending_globally_active.take()
            && pending.emit_focus_applied
        {
            self.emit(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied {
                    focus_gen: pending.focus_gen,
                    target,
                },
                at: self.now_sim(),
            });
        }
    }

    /// `None` rejects an unverified lifetime. An accepted ICCCM `NoInput`
    /// request, in contrast, can legitimately return `Some(Immediate(None))`.
    fn transfer_focus_to_window(
        &mut self,
        target_win: Option<Window>,
        raise: bool,
        explicit_ts: Option<Timestamp>,
        park_fallback_if_no_input: bool,
    ) -> Option<IcccmFocusResult> {
        let ts = explicit_ts.unwrap_or_else(|| self.fetch_live_timestamp());
        let conn = Arc::clone(&self.conn);
        let _guard = if let Some(win) = target_win {
            let tracked = self.tracked.get(&win)?;
            Some(WindowGrab::verified(
                &conn,
                &self.atoms,
                win,
                tracked.lifetime,
            )?)
        } else {
            None
        };
        let resolved_target =
            target_win.and_then(|w| self.tracked.get(&w).map(|t| (w, t.focus_model)));
        if let Some((win, X11FocusModel::NoInput)) = resolved_target {
            if raise {
                let _ = self
                    .conn
                    .configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
            }
            if !park_fallback_if_no_input {
                // Clicking a `NoInput` window must NOT corrupt passive click-to-focus grabs (`H5`).
                return Some(IcccmFocusResult::Immediate(None));
            }
        }
        if let Some(prev) = self.focused_win
            && Some(prev) != target_win
            && self.tracked.contains_key(&prev)
        {
            grab_click_to_focus(self.conn.as_ref(), prev);
        }
        if let Some((win, model)) = resolved_target {
            if model != X11FocusModel::NoInput {
                ungrab_click_to_focus(self.conn.as_ref(), win);
            }
            set_net_wm_state_atom(
                self.conn.as_ref(),
                &self.atoms,
                win,
                self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                false,
            );
            if raise {
                let _ = self
                    .conn
                    .configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
            }
            let applied = apply_icccm_focus(
                self.conn.as_ref(),
                self.screen.root,
                &self.atoms,
                self.ownership.wm_check_win,
                Some((win, model)),
                ts,
                park_fallback_if_no_input,
            );
            if let Some(seq) = applied.request_seq {
                self.last_focus_set_seq = self.last_focus_set_seq.max(seq);
            }
            if matches!(applied.result, IcccmFocusResult::Immediate(Some(_))) {
                self.focused_win = Some(win);
            } else if matches!(applied.result, IcccmFocusResult::Immediate(None))
                && park_fallback_if_no_input
            {
                self.focused_win = None;
            }
            Some(applied.result)
        } else {
            let applied = apply_icccm_focus(
                self.conn.as_ref(),
                self.screen.root,
                &self.atoms,
                self.ownership.wm_check_win,
                None,
                ts,
                true,
            );
            if let Some(seq) = applied.request_seq {
                self.last_focus_set_seq = self.last_focus_set_seq.max(seq);
            }
            self.focused_win = None;
            Some(applied.result)
        }
    }

    fn handle_activate_settings_window(&mut self, pid: u32) {
        if pid == 0 {
            return;
        }
        if let Some((win, tracked_pid)) = self.settings_window
            && tracked_pid == pid
            && self.activate_settings_x11_window(win)
        {
            return;
        }
        let Some(tree) = self
            .conn
            .query_tree(self.screen.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        for win in tree.children.into_iter().rev() {
            if win == self.ownership.wm_check_win || self.tracked.contains_key(&win) {
                continue;
            }
            if let Ok(info) = inspect_window(self.conn.as_ref(), &self.screen, &self.atoms, win)
                && info.pid == pid
                && is_normal_settings_x11_window(&info)
                && (info.map_state != MapState::UNMAPPED
                    || info.wm_state_code == Some(WM_STATE_ICONIC))
            {
                self.settings_window = Some((win, pid));
                self.activate_settings_x11_window(win);
                return;
            }
        }
    }

    fn activate_settings_x11_window(&mut self, win: Window) -> bool {
        let Ok(info) = inspect_window(self.conn.as_ref(), &self.screen, &self.atoms, win) else {
            if self.settings_window.is_some_and(|(w, _)| w == win) {
                self.settings_window = None;
            }
            return false;
        };
        let ts = self.fetch_live_timestamp();
        let _ = self.conn.map_window(win);
        set_wm_state(self.conn.as_ref(), &self.atoms, win, WM_STATE_NORMAL);
        set_net_wm_state_hidden(self.conn.as_ref(), &self.atoms, win, false);
        if let Some(prev) = self.focused_win.take()
            && self.tracked.contains_key(&prev)
        {
            grab_click_to_focus(self.conn.as_ref(), prev);
        }
        self.clear_pending_globally_active(None);
        let _ = self
            .conn
            .configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let applied = apply_icccm_focus(
            self.conn.as_ref(),
            self.screen.root,
            &self.atoms,
            self.ownership.wm_check_win,
            Some((win, info.classification.focus_model)),
            ts,
            false,
        );
        if let Some(seq) = applied.request_seq {
            self.last_focus_set_seq = self.last_focus_set_seq.max(seq);
        }
        let _ = self.conn.flush();
        true
    }

    fn handle_warp_pointer(&mut self, point: Point) {
        let x = clamp_i16(point.x);
        let y = clamp_i16(point.y);
        if let Ok(cookie) = self
            .conn
            .warp_pointer(x11rb::NONE, self.screen.root, 0, 0, 0, 0, x, y)
        {
            self.last_warp_seq = cookie.sequence_number();
            // Advance X server sequence to `last_warp_seq + 1` so subsequent real user
            // `EnterNotify` events carry `seq > last_warp_seq` (`H6`)!
            let _ = self.conn.no_operation();
            let _ = self.conn.flush();
        }
    }

    fn handle_close_window(
        &mut self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        lifetime: Option<[u32; 4]>,
    ) {
        let ts = self.fetch_live_timestamp();
        let target = handle_to_x11_window(handle)
            .and_then(|win| self.tracked.get(&win))
            .filter(|t| Some(t.lifetime) == lifetime);
        let Some((win, supports_delete, guard)) = target.and_then(|t| {
            Some((
                t.window,
                t.supports_delete,
                WindowGrab::verified(&self.conn, &self.atoms, t.window, t.lifetime)?,
            ))
        }) else {
            self.emit(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.now_sim(),
            });
            return;
        };
        let closed = close_x11_window(self.conn.as_ref(), &self.atoms, win, supports_delete, ts);
        drop(guard);
        let _ = self.conn.flush();
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::CloseDispatched { closed }),
            at: self.now_sim(),
        });
    }

    fn handle_fetch_titles(&self, token: CommandToken, handles: Vec<PlatformWindowHandle>) {
        let mut results = Vec::with_capacity(handles.len());
        for handle in handles {
            let title = handle_to_x11_window(handle)
                .and_then(|win| read_window_name(self.conn.as_ref(), win, &self.atoms));
            results.push((handle, title));
        }
        self.emit(PlatformEvent::RpcResult {
            token,
            result: Ok(RpcPayload::WindowTitles(results)),
            at: self.now_sim(),
        });
    }

    fn handle_dump_debug_info(&self, token: CommandToken, handle: PlatformWindowHandle) {
        let res = match handle_to_x11_window(handle)
            .and_then(|win| inspect_window(self.conn.as_ref(), &self.screen, &self.atoms, win).ok())
        {
            Some(info) => {
                use std::fmt::Write;
                let mut out = format_x11_debug_info(&info);
                if let Some(t) = self.tracked.get(&info.window) {
                    let (generation, result) = t.last_hide.unwrap_or((0, "none"));
                    let _ = write!(
                        out,
                        "\nx11_worker: hide_gen={generation} hide_result={result} verified_show={:?}",
                        t.last_verified_show
                    );
                }
                Ok(RpcPayload::WindowDebugInfo(out))
            }
            None => Err(PlatformError::WindowGone),
        };
        self.emit(PlatformEvent::RpcResult {
            token,
            result: res,
            at: self.now_sim(),
        });
    }

    fn handle_query_pointer(&self, token: CommandToken) {
        let res = match self
            .conn
            .query_pointer(self.screen.root)
            .map_err(ReplyError::from)
            .and_then(x11rb::cookie::Cookie::reply)
        {
            Ok(reply) => Ok(RpcPayload::PointerPosition(Point::new(
                i32::from(reply.root_x),
                i32::from(reply.root_y),
            ))),
            Err(err) => Err(PlatformError::OsError(err.to_string())),
        };
        self.emit(PlatformEvent::RpcResult {
            token,
            result: res,
            at: self.now_sim(),
        });
    }

    fn handle_set_native_window_state(
        &mut self,
        token: CommandToken,
        handle: PlatformWindowHandle,
        op: NativeWindowStateOp,
        lifetime: Option<[u32; 4]>,
    ) {
        let Some(win) = handle_to_x11_window(handle) else {
            self.emit(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.now_sim(),
            });
            return;
        };
        if self
            .tracked
            .get(&win)
            .is_none_or(|t| Some(t.lifetime) != lifetime)
        {
            self.emit(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.now_sim(),
            });
            return;
        }
        let result = match op {
            NativeWindowStateOp::SetFullscreen(_) if self.tracked[&win].is_minimized => Err(
                PlatformError::OsError("cannot fullscreen an iconic window".into()),
            ),
            NativeWindowStateOp::SetFullscreen(desired) => {
                let conn = Arc::clone(&self.conn);
                let Some(_guard) =
                    WindowGrab::verified(&conn, &self.atoms, win, self.tracked[&win].lifetime)
                else {
                    self.emit(PlatformEvent::RpcResult {
                        token,
                        result: Err(PlatformError::WindowGone),
                        at: self.now_sim(),
                    });
                    return;
                };
                let prev = self.tracked.get(&win).is_some_and(|t| t.is_fullscreen);
                let next = desired.unwrap_or(!prev);
                let changed = next != prev;
                if changed {
                    self.apply_fullscreen_transition(win, next, false);
                }
                Ok(RpcPayload::NativeWindowStateApplied {
                    changed,
                    active: next,
                })
            }
            NativeWindowStateOp::Minimize => {
                self.minimize_x11_window(win)
                    .map(|changed| RpcPayload::NativeWindowStateApplied {
                        changed,
                        active: true,
                    })
            }
        };
        self.emit(PlatformEvent::RpcResult {
            token,
            result,
            at: self.now_sim(),
        });
    }

    /// Shared X11 minimize transition used by BOTH `SetNativeWindowState(Minimize)` and client
    /// `WM_CHANGE_STATE(IconicState)` (`C2`).
    fn minimize_x11_window(&mut self, win: Window) -> Result<bool, PlatformError> {
        let previous = self
            .tracked
            .get(&win)
            .ok_or(PlatformError::WindowGone)?
            .lifetime;
        let lifetime = random_lifetime()
            .ok()
            .map(lifetime_words)
            .filter(|&token| token != [0; 4] && token != previous)
            .ok_or_else(|| PlatformError::OsError("cannot allocate X11 minimize marker".into()))?;
        // Cancelling globally active focus may send an event to a full inbox.
        if self.pending_globally_active.is_some_and(|p| p.win == win) {
            self.clear_pending_globally_active(None);
        }
        let conn = Arc::clone(&self.conn);
        self.deferred_maps.remove(&win);
        if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
            self.cancel_active_drag(false, false);
            // Release Brain's drag state even if the marker check fails.
            // The causal sink may block, so notify before grabbing the server.
            self.emit(PlatformEvent::BridgeDragCancelled { at: self.now_sim() });
        }
        let Some(guard) = WindowGrab::verified(&conn, &self.atoms, win, previous) else {
            if let Some(tracked) = self.tracked.get_mut(&win) {
                tracked.quarantined_from.get_or_insert(previous);
                tracked.lifetime = [0; 4];
            }
            return Err(PlatformError::WindowGone);
        };
        if self.focused_win == Some(win) {
            let _ = self.transfer_focus_to_window(None, false, None, true);
        }
        let tracked = self
            .tracked
            .get_mut(&win)
            .ok_or(PlatformError::WindowGone)?;
        let changed = !tracked.is_minimized;
        if tracked.is_fullscreen {
            tracked.is_fullscreen = false;
            set_net_wm_state_atom(
                self.conn.as_ref(),
                &self.atoms,
                win,
                self.atoms._NET_WM_STATE_FULLSCREEN,
                false,
            );
        }
        commit_minimize(&conn, &self.atoms, tracked, lifetime)?;
        drop(guard);
        // Also emit on RPC and repeat: timeouts and queued activations must
        // not leave the Brain stamping plans with the retired token.
        self.emit(PlatformEvent::X11Minimized {
            handle: PlatformWindowHandle(u64::from(win)),
            previous,
            lifetime,
            at: self.now_sim(),
        });
        Ok(changed)
    }

    /// Direct unminimize fallback used when the WM is inactive (`enable off` / `--read-only`)
    /// so user-minimized windows are never stranded unmapped (`v0.4.0 H2`).
    fn unminimize_x11_window_directly(&mut self, win: Window) {
        let Some(tracked) = self.tracked.get_mut(&win) else {
            return;
        };
        if !tracked.is_minimized {
            return;
        }
        let Some(guard) = WindowGrab::verified(&self.conn, &self.atoms, win, tracked.lifetime)
        else {
            return;
        };
        if set_visibility(&self.conn, &self.atoms, win, false).is_none()
            || !crate::icccm::map_and_verify(&self.conn, win)
        {
            return;
        }
        tracked.is_minimized = false;
        tracked.is_hidden = false;
        set_net_wm_state_atom(
            self.conn.as_ref(),
            &self.atoms,
            win,
            self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
            false,
        );
        drop(guard);
        let _ = self.transfer_focus_to_window(Some(win), true, None, false);
        let _ = self.conn.flush();
        self.emit(PlatformEvent::WindowStateChanged {
            handle: PlatformWindowHandle(u64::from(win)),
            is_native_fullscreen: None,
            is_minimized: Some(false),
            is_app_hidden: None,
            at: self.now_sim(),
        });
    }

    fn handle_sync_ewmh_desktops(&mut self, snapshot: &WorkspaceDesktopSnapshot) {
        let num_desktops = u32::try_from(snapshot.workspace_names.len().max(1)).unwrap_or(u32::MAX);
        self.ewmh_workspace_names
            .clone_from(&snapshot.workspace_names);
        self.ewmh_current_desktop = snapshot.current_desktop;

        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.screen.root,
            self.atoms._NET_NUMBER_OF_DESKTOPS,
            AtomEnum::CARDINAL,
            &[num_desktops],
        );

        let mut names_bytes = Vec::new();
        for name in &snapshot.workspace_names {
            names_bytes.extend_from_slice(name.as_bytes());
            names_bytes.push(0);
        }
        let _ = self.conn.change_property8(
            PropMode::REPLACE,
            self.screen.root,
            self.atoms._NET_DESKTOP_NAMES,
            self.atoms.UTF8_STRING,
            &names_bytes,
        );

        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.screen.root,
            self.atoms._NET_CURRENT_DESKTOP,
            AtomEnum::CARDINAL,
            &[snapshot.current_desktop],
        );

        // Cache per-window `_NET_WM_DESKTOP` so unchanged windows don't suffer PropertyNotify churn (`M4`).
        for &(handle, desktop_idx) in &snapshot.window_desktops {
            if let Some(win) = handle_to_x11_window(handle)
                && let Some(tracked) = self
                    .tracked
                    .get_mut(&win)
                    .filter(|t| t.quarantined_from.is_none())
                && tracked.last_published_desktop != Some(desktop_idx)
            {
                tracked.last_published_desktop = Some(desktop_idx);
                let _ = self.conn.change_property32(
                    PropMode::REPLACE,
                    win,
                    self.atoms._NET_WM_DESKTOP,
                    AtomEnum::CARDINAL,
                    &[desktop_idx],
                );
            }
        }

        // Publish `4 * N` cardinals for single-monitor `_NET_WORKAREA`, or delete on multi-monitor (`H1`).
        let has_workarea = snapshot.workarea.is_some();
        if let Some(wa) = snapshot.workarea {
            let count = usize::try_from(num_desktops).unwrap_or(1);
            let x = u32::try_from(wa.x.max(0)).unwrap_or(0);
            let y = u32::try_from(wa.y.max(0)).unwrap_or(0);
            let w = u32::try_from(wa.width.max(0)).unwrap_or(0);
            let h = u32::try_from(wa.height.max(0)).unwrap_or(0);
            let mut workareas = Vec::with_capacity(count.saturating_mul(4));
            for _ in 0..count {
                workareas.extend_from_slice(&[x, y, w, h]);
            }
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                self.screen.root,
                self.atoms._NET_WORKAREA,
                AtomEnum::CARDINAL,
                &workareas,
            );
        } else {
            let _ = self
                .conn
                .delete_property(self.screen.root, self.atoms._NET_WORKAREA);
        }
        if self.ewmh_workarea_published != Some(has_workarea) {
            self.ewmh_workarea_published = Some(has_workarea);
            let supported = self.atoms.supported_ewmh_atoms(has_workarea);
            let _ = self.conn.change_property32(
                PropMode::REPLACE,
                self.screen.root,
                self.atoms._NET_SUPPORTED,
                AtomEnum::ATOM,
                &supported,
            );
        }
        let _ = self.conn.flush();
    }

    fn quarantined(&self, win: Window) -> bool {
        self.tracked
            .get(&win)
            .is_some_and(|t| t.quarantined_from.is_some())
    }

    fn before_adoption(
        deferred: &mut BTreeSet<Window>,
        event: &Event,
        seq: u64,
        boundary: u64,
    ) -> bool {
        // Cancel the old request even when its event predates the adoption.
        match event {
            Event::DestroyNotify(e) => {
                deferred.remove(&e.window);
            }
            Event::UnmapNotify(e) if !event.server_generated() => {
                deferred.remove(&e.window);
            }
            _ => {}
        }
        seq < boundary
            && matches!(
                event,
                Event::DestroyNotify(_) | Event::UnmapNotify(_) | Event::MapNotify(_)
            )
    }

    #[allow(clippy::too_many_lines)]
    fn handle_event(&mut self, event: Event, seq: u64) -> bool {
        if Self::before_adoption(&mut self.deferred_maps, &event, seq, self.boundary) {
            return false;
        }
        let server_generated = event.server_generated();
        // Configuration and EWMH requests do not carry plan stamps. Keep
        // lifecycle events flowing, but deny all native client mutations
        // until this adoption ends. ButtonPress must still replay the grab.
        let target = match &event {
            Event::ClientMessage(e) => Some(e.window),
            Event::ConfigureRequest(e) => Some(e.window),
            Event::PropertyNotify(e) => Some(e.window),
            Event::MapRequest(e) => Some(e.window),
            Event::MapNotify(e) => Some(e.window),
            Event::FocusIn(e) => Some(e.event),
            Event::EnterNotify(e) => Some(e.event),
            _ => None,
        };
        if target.is_some_and(|win| self.quarantined(win)) {
            return false;
        }
        match event {
            Event::ClientMessage(ev) => self.handle_client_message(&ev),
            Event::MapRequest(ev) if server_generated => self.handle_map_request(ev.window),
            Event::MapNotify(ev) => self.handle_map_notify(ev.window),
            Event::ConfigureRequest(ev) => self.handle_configure_request(&ev),
            Event::UnmapNotify(ev) => self.handle_unmap_notify(ev.window, server_generated, seq),
            Event::DestroyNotify(ev) => self.handle_destroy_notify(ev.window),
            Event::PropertyNotify(ev) => {
                self.advance_timestamp(ev.time);
                self.handle_property_notify(ev.window, ev.atom);
            }
            Event::KeyPress(ev) => {
                self.advance_timestamp(ev.time);
                let now = Instant::now();
                let is_repeat = self
                    .held_keys
                    .insert(ev.detail, now)
                    .is_some_and(|prev| now.duration_since(prev) < HELD_KEY_STALE_TIMEOUT);
                if let Some((binding_id, repeatable)) =
                    self.grabs.resolve_keypress(ev.detail, u16::from(ev.state))
                    && (!is_repeat || repeatable)
                {
                    self.emit(PlatformEvent::HotkeyTriggered {
                        binding_id,
                        at: self.now_sim(),
                    });
                }
            }
            Event::KeyRelease(ev) => {
                self.advance_timestamp(ev.time);
                self.held_keys.remove(&ev.detail);
            }
            Event::ButtonPress(ev) => {
                self.advance_timestamp(ev.time);
                let _replay = ReplayPointerGuard {
                    conn: Arc::clone(&self.conn),
                    time: ev.time,
                };
                if self.active_drag.is_none()
                    && !self.quarantined(ev.event)
                    && let Some((is_floating, focus_model)) = self
                        .tracked
                        .get(&ev.event)
                        .map(|t| (t.is_floating, t.focus_model))
                {
                    if focus_model == X11FocusModel::NoInput {
                        // `NoInput` window: raise if floating, never swap click-to-focus grabs
                        // or emit a spurious `WindowFocused` (`H5`).
                        if is_floating {
                            let _ = self.conn.configure_window(
                                ev.event,
                                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                            );
                            let _ = self.conn.flush();
                        }
                    } else {
                        // Immediately transfer X11 focus + ungrab Button1 on clicked window BEFORE
                        // `AllowEvents(REPLAY_POINTER)` so keyboard input moves to the clicked window
                        // and floating windows raise cleanly (`C3`, `M3`, `H5`)!
                        self.clear_pending_globally_active(None);
                        match self.transfer_focus_to_window(
                            Some(ev.event),
                            is_floating,
                            Some(ev.time),
                            false,
                        ) {
                            None => return false,
                            Some(IcccmFocusResult::PendingGloballyActive(win)) => {
                                self.pending_globally_active = Some(PendingGloballyActive {
                                    win,
                                    focus_gen: 0,
                                    deadline: Instant::now() + GLOBALLY_ACTIVE_FOCUS_TIMEOUT,
                                    emit_focus_applied: false,
                                });
                            }
                            Some(IcccmFocusResult::Immediate(_)) => {
                                self.pending_globally_active = None;
                            }
                        }
                        self.emit(PlatformEvent::WindowFocused {
                            handle: Some(PlatformWindowHandle(u64::from(ev.event))),
                            explicit_user_click: true,
                            at: self.now_sim(),
                        });
                    }
                }
            }
            Event::MotionNotify(ev) => {
                self.advance_timestamp(ev.time);
                self.handle_drag_motion(
                    Point::new(i32::from(ev.root_x), i32::from(ev.root_y)),
                    u16::from(ev.state),
                );
            }
            Event::ButtonRelease(ev) => {
                self.advance_timestamp(ev.time);
                self.handle_drag_button_release(
                    ev.detail,
                    Point::new(i32::from(ev.root_x), i32::from(ev.root_y)),
                );
            }
            Event::FocusIn(ev) => {
                self.handle_focus_in(ev.event, ev.mode, ev.detail, seq);
            }
            Event::FocusOut(ev) => {
                if ev.mode == NotifyMode::GRAB {
                    self.held_keys.clear();
                }
            }
            Event::EnterNotify(ev) => {
                self.advance_timestamp(ev.time);
                if self.active_drag.is_none()
                    && ev.mode == NotifyMode::NORMAL
                    && ev.detail != NotifyDetail::INFERIOR
                    && seq > self.last_warp_seq
                    && self.tracked.contains_key(&ev.event)
                {
                    self.emit(PlatformEvent::PointerMoved {
                        point: Point::new(i32::from(ev.root_x), i32::from(ev.root_y)),
                        hit: aero_platform::PointerHit::OsWindow(PlatformWindowHandle(u64::from(
                            ev.event,
                        ))),
                        at: self.now_sim(),
                    });
                }
            }
            Event::MappingNotify(ev) if ev.request == Mapping::POINTER => {}
            Event::MappingNotify(_) | Event::XkbMapNotify(_) | Event::XkbNewKeyboardNotify(_) => {
                self.held_keys.clear();
                self.live_keymap = X11Keymap::load_live(self.conn.as_ref());
                let (grabs, warnings) = ActiveX11Grabs::apply(
                    self.conn.as_ref(),
                    self.screen.root,
                    &self.live_keymap,
                    self.active_keymap.as_ref(),
                    self.use_physical_preset,
                );
                self.grabs = grabs;
                for warning in &warnings {
                    eprintln!("WARN: X11 keymap refresh grab warning: {warning}");
                }
            }
            Event::RandrScreenChangeNotify(ev) => {
                self.screen.width_in_pixels = ev.width;
                self.screen.height_in_pixels = ev.height;
                self.randr_debounce_deadline = Some(Instant::now() + RANDR_HOTPLUG_DEBOUNCE);
            }
            Event::RandrNotify(_) => {
                self.randr_debounce_deadline = Some(Instant::now() + RANDR_HOTPLUG_DEBOUNCE);
            }
            Event::SelectionClear(ev) if ev.selection == self.ownership.wm_selection_atom => {
                self.advance_timestamp(ev.time);
                let summary = self.restore_hidden_and_teardown(&[], true);
                if let Ok(mut g) = self.teardown_summary.lock() {
                    *g = Some(summary);
                }
                // Store `stopped` BEFORE emitting `ShutdownRequested` so clean-exit sees `summary` (`C5`).
                self.stopped.store(true, Ordering::Release);
                self.emit(PlatformEvent::ShutdownRequested);
                return true;
            }
            Event::Error(err) => self.handle_x11_error(seq, err.error_kind),
            _ => {}
        }
        false
    }

    fn handle_focus_in(&mut self, win: Window, mode: NotifyMode, detail: NotifyDetail, seq: u64) {
        if mode == NotifyMode::UNGRAB {
            self.held_keys.clear();
            return;
        }
        if mode == NotifyMode::GRAB
            || matches!(detail, NotifyDetail::INFERIOR | NotifyDetail::POINTER)
        {
            return;
        }
        // Drop stale `FocusIn` echoes generated BEFORE our most recent `SetInputFocus` /
        // `WM_TAKE_FOCUS` request (`seq < last_focus_set_seq`) so rapid click/focus transitions
        // never clobber `focused_win`, passive grabs, or an active `_NET_WM_MOVERESIZE` drag!
        if seq < self.last_focus_set_seq {
            return;
        }
        if let Some(pending) = self.pending_globally_active
            && pending.win == win
        {
            self.pending_globally_active = None;
            self.focused_win = Some(win);
            set_net_wm_state_atom(
                self.conn.as_ref(),
                &self.atoms,
                win,
                self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                false,
            );
            set_net_active_window(self.conn.as_ref(), self.screen.root, &self.atoms, win);
            let _ = self.conn.flush();
            if pending.emit_focus_applied {
                self.emit(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::FocusApplied {
                        focus_gen: pending.focus_gen,
                        target: Some(PlatformWindowHandle(u64::from(win))),
                    },
                    at: self.now_sim(),
                });
            }
            return;
        }
        if self.tracked.contains_key(&win) {
            set_net_wm_state_atom(
                self.conn.as_ref(),
                &self.atoms,
                win,
                self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                false,
            );
            if self.focused_win == Some(win) {
                let _ = self.conn.flush();
            } else {
                if let Some(prev) = self.focused_win
                    && self.tracked.contains_key(&prev)
                {
                    grab_click_to_focus(self.conn.as_ref(), prev);
                }
                ungrab_click_to_focus(self.conn.as_ref(), win);
                self.focused_win = Some(win);
                set_net_active_window(self.conn.as_ref(), self.screen.root, &self.atoms, win);
                let _ = self.conn.flush();
                self.emit(PlatformEvent::WindowFocused {
                    handle: Some(PlatformWindowHandle(u64::from(win))),
                    explicit_user_click: false,
                    at: self.now_sim(),
                });
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_client_message(&mut self, ev: &ClientMessageEvent) {
        if ev.type_ == self.atoms._AERO_WAKEUP {
            return;
        }
        if ev.format != 32 {
            return;
        }
        let data = ev.data.as_data32();

        if ev.type_ == self.atoms._NET_WM_STATE && self.tracked.contains_key(&ev.window) {
            let action = data[0];
            if action > 2 {
                return;
            }
            let props = if data[1] != 0 && data[1] == data[2] {
                [data[1], 0]
            } else {
                [data[1], data[2]]
            };
            for prop in props {
                if prop == 0 {
                    continue;
                }
                if prop == self.atoms._NET_WM_STATE_FULLSCREEN {
                    let prev = self
                        .tracked
                        .get(&ev.window)
                        .is_some_and(|t| t.is_fullscreen);
                    let next = match action {
                        0 => false,
                        1 => true,
                        _ => !prev,
                    };
                    if next != prev {
                        self.apply_fullscreen_transition(ev.window, next, true);
                    }
                } else if prop == self.atoms._NET_WM_STATE_DEMANDS_ATTENTION {
                    let cur = read_net_wm_state(self.conn.as_ref(), ev.window, &self.atoms)
                        .demands_attention;
                    let next = match action {
                        0 => false,
                        1 => true,
                        _ => !cur,
                    };
                    // Never mark an already-focused window as demanding attention (ADD or TOGGLE, `L2`).
                    if next && self.focused_win == Some(ev.window) {
                        continue;
                    }
                    set_net_wm_state_atom(
                        self.conn.as_ref(),
                        &self.atoms,
                        ev.window,
                        self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                        next,
                    );
                    let _ = self.conn.flush();
                } else if prop == self.atoms._NET_WM_STATE_SKIP_TASKBAR
                    || prop == self.atoms._NET_WM_STATE_SKIP_PAGER
                    || prop == self.atoms._NET_WM_STATE_ABOVE
                    || prop == self.atoms._NET_WM_STATE_BELOW
                    || prop == self.atoms._NET_WM_STATE_STICKY
                {
                    let cur_state = read_net_wm_state(self.conn.as_ref(), ev.window, &self.atoms);
                    let cur = if prop == self.atoms._NET_WM_STATE_SKIP_TASKBAR {
                        cur_state.skip_taskbar
                    } else if prop == self.atoms._NET_WM_STATE_SKIP_PAGER {
                        cur_state.skip_pager
                    } else if prop == self.atoms._NET_WM_STATE_ABOVE {
                        cur_state.above
                    } else if prop == self.atoms._NET_WM_STATE_BELOW {
                        cur_state.below
                    } else {
                        cur_state.sticky
                    };
                    let next = match action {
                        0 => false,
                        1 => true,
                        _ => !cur,
                    };
                    set_net_wm_state_atom(self.conn.as_ref(), &self.atoms, ev.window, prop, next);
                    let _ = self.conn.flush();
                }
            }
            return;
        }
        if ev.type_ == self.atoms._NET_ACTIVE_WINDOW {
            let source = data[0];
            self.advance_timestamp(data[1]);
            if let Some(is_minimized) = self.tracked.get(&ev.window).map(|t| t.is_minimized) {
                if source == 2 {
                    if !self.wm_active && is_minimized {
                        // Direct unminimize when disabled / `--read-only` so windows are never
                        // stranded unmapped (`v0.4.0 H2`).
                        self.unminimize_x11_window_directly(ev.window);
                    } else {
                        // Pager / panel explicit activation: route through Brain Lane 2 so unhide /
                        // unminimize Stage A maps the window strictly before Stage B FocusOp (`C3`).
                        self.emit(PlatformEvent::ExternalActivateWindowRequested {
                            handle: PlatformWindowHandle(u64::from(ev.window)),
                            at: self.now_sim(),
                        });
                    }
                } else if self.focused_win != Some(ev.window) {
                    // Unsolicited app activation (`source == 0 | 1`): mark urgency instead of stealing focus.
                    set_net_wm_state_atom(
                        self.conn.as_ref(),
                        &self.atoms,
                        ev.window,
                        self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                        true,
                    );
                    let _ = self.conn.flush();
                }
            }
            return;
        }
        if ev.type_ == self.atoms.WM_CHANGE_STATE && self.tracked.contains_key(&ev.window) {
            if data[0] == WM_STATE_ICONIC {
                let _ = self.minimize_x11_window(ev.window);
            }
            return;
        }
        if ev.type_ == self.atoms._NET_CURRENT_DESKTOP {
            let idx = data[0];
            self.advance_timestamp(data[1]);
            if let Some(ws_name) = usize::try_from(idx)
                .ok()
                .and_then(|i| self.ewmh_workspace_names.get(i))
                .cloned()
            {
                self.emit(PlatformEvent::ExternalDesktopSwitchRequested {
                    workspace: ws_name,
                    at: self.now_sim(),
                });
            } else {
                // Re-assert authoritative `_NET_CURRENT_DESKTOP` on out-of-bounds pager requests (`H2`).
                let _ = self.conn.change_property32(
                    PropMode::REPLACE,
                    self.screen.root,
                    self.atoms._NET_CURRENT_DESKTOP,
                    AtomEnum::CARDINAL,
                    &[self.ewmh_current_desktop],
                );
                let _ = self.conn.flush();
            }
            return;
        }
        if ev.type_ == self.atoms._NET_WM_DESKTOP {
            let Some(tracked) = self.tracked.get(&ev.window) else {
                return;
            };
            let idx = data[0];
            let target_ws = if idx == 0xFFFF_FFFF {
                None
            } else {
                usize::try_from(idx)
                    .ok()
                    .and_then(|i| self.ewmh_workspace_names.get(i))
                    .cloned()
            };
            if let Some(ws_name) = target_ws {
                self.emit(PlatformEvent::ExternalMoveWindowToDesktopRequested {
                    handle: PlatformWindowHandle(u64::from(ev.window)),
                    workspace: ws_name,
                    at: self.now_sim(),
                });
            } else {
                // Reject `0xFFFF_FFFF` (sticky) or out-of-bounds desktop index & re-assert (`H2`).
                let cur_desktop = tracked
                    .last_published_desktop
                    .unwrap_or(self.ewmh_current_desktop);
                let _ = self.conn.change_property32(
                    PropMode::REPLACE,
                    ev.window,
                    self.atoms._NET_WM_DESKTOP,
                    AtomEnum::CARDINAL,
                    &[cur_desktop],
                );
                let _ = self.conn.flush();
            }
            return;
        }
        if ev.type_ == self.atoms._NET_CLOSE_WINDOW {
            self.advance_timestamp(data[0]);
            if self.tracked.contains_key(&ev.window) {
                self.emit(PlatformEvent::ExternalCloseWindowRequested {
                    handle: PlatformWindowHandle(u64::from(ev.window)),
                    at: self.now_sim(),
                });
            }
            return;
        }
        if ev.type_ == self.atoms._NET_WM_MOVERESIZE {
            self.handle_net_wm_moveresize(ev.window, data);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_net_wm_moveresize(&mut self, win: Window, data: [u32; 5]) {
        match parse_moveresize_direction(data[2]) {
            MoveResizeAction::Cancel => {
                if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
                    self.cancel_active_drag(true, true);
                }
            }
            MoveResizeAction::Ignore => {}
            MoveResizeAction::Start(direction) => {
                // Reject drags when WM is disabled / `--read-only`, when a DIFFERENT window owns
                // an active drag, or when `button > 5` — strictly BEFORE mutating focus (`H1`).
                if !self.wm_active
                    || data[3] > 5
                    || self.active_drag.as_ref().is_some_and(|d| d.window != win)
                {
                    return;
                }
                let Some((start_visible_rect, start_outer_rect, focus_model)) = self
                    .tracked
                    .get(&win)
                    .filter(|t| !t.is_hidden && !t.is_minimized && !t.is_fullscreen)
                    .map(|t| {
                        (
                            t.last_observed_visible_rect,
                            t.last_enforced_outer_rect,
                            t.focus_model,
                        )
                    })
                else {
                    return;
                };
                if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
                    self.cancel_active_drag(true, true);
                }

                // Grab pointer with `CURRENT_TIME` and validate button + pointer bounds STRICTLY
                // BEFORE touching focus or raising `win` (`C4`, `H1`).
                let grab_ok = self
                    .conn
                    .grab_pointer(
                        false,
                        self.screen.root,
                        EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                        x11rb::NONE,
                        x11rb::NONE,
                        x11rb::CURRENT_TIME,
                    )
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|r| r.status == GrabStatus::SUCCESS);
                if !grab_ok {
                    return;
                }

                let Some(ptr) = self
                    .conn
                    .query_pointer(self.screen.root)
                    .ok()
                    .and_then(|c| c.reply().ok())
                else {
                    let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
                    let _ = self.conn.flush();
                    return;
                };
                let start_pointer = Point::new(i32::from(ptr.root_x), i32::from(ptr.root_y));
                let Some((initiating_button, initiating_mask)) =
                    resolve_initiating_button(data[3], u16::from(ptr.mask))
                else {
                    let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
                    let _ = self.conn.flush();
                    return;
                };
                // Prevent cross-window pointer hijack: pointer must lie inside `win`'s outer
                // bounds (+ 16px CSD resize-border margin, `v0.4.0 H1`).
                if !start_outer_rect.outset(16).contains_point(start_pointer) {
                    let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
                    let _ = self.conn.flush();
                    return;
                }

                if self.focused_win != Some(win) && focus_model != X11FocusModel::NoInput {
                    self.clear_pending_globally_active(None);
                    match self.transfer_focus_to_window(Some(win), true, None, false) {
                        None => {
                            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
                            let _ = self.conn.flush();
                            return;
                        }
                        Some(IcccmFocusResult::PendingGloballyActive(w)) => {
                            self.pending_globally_active = Some(PendingGloballyActive {
                                win: w,
                                focus_gen: 0,
                                deadline: Instant::now() + GLOBALLY_ACTIVE_FOCUS_TIMEOUT,
                                emit_focus_applied: false,
                            });
                        }
                        Some(IcccmFocusResult::Immediate(_)) => {
                            self.pending_globally_active = None;
                        }
                    }
                    self.emit(PlatformEvent::WindowFocused {
                        handle: Some(PlatformWindowHandle(u64::from(win))),
                        explicit_user_click: true,
                        at: self.now_sim(),
                    });
                }

                let _ = self
                    .conn
                    .configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
                let _ = self.conn.flush();

                let now = Instant::now();
                self.active_drag = Some(ActiveX11Drag {
                    window: win,
                    direction,
                    initiating_button,
                    initiating_mask,
                    start_pointer,
                    start_visible_rect,
                    start_outer_rect,
                    last_visible_rect: start_visible_rect,
                    pending_visible_rect: None,
                    last_flush_at: now.checked_sub(DRAG_CONFIGURE_THROTTLE).unwrap_or(now),
                    next_flush_deadline: None,
                });
                self.emit(PlatformEvent::UserDragStarted {
                    handle: PlatformWindowHandle(u64::from(win)),
                    alt_move_start: (direction == MoveResizeDirection::Move
                        && initiating_button == 1
                        && (u16::from(ptr.mask) & self.live_keymap.modifiers.alt) != 0
                        && (u16::from(ptr.mask) & self.live_keymap.modifiers.level3_mod) == 0)
                        .then_some(start_visible_rect),
                    at: self.now_sim(),
                });
            }
        }
    }

    fn handle_drag_motion(&mut self, pointer: Point, state_mask: u16) {
        let Some((direction, start_visible, start_pointer, initiating_mask)) =
            self.active_drag.as_ref().map(|d| {
                (
                    d.direction,
                    d.start_visible_rect,
                    d.start_pointer,
                    d.initiating_mask,
                )
            })
        else {
            return;
        };
        // Lost-release escape hatch (`C4`): if initiating button is no longer held, finish drag!
        if (state_mask & initiating_mask) == 0 {
            self.finish_active_drag(pointer);
            return;
        }
        let next_visible =
            compute_moveresize_rect(direction, start_visible, start_pointer, pointer);
        let now = Instant::now();
        let should_flush_now = self.active_drag.as_mut().is_some_and(|drag| {
            if next_visible == drag.last_visible_rect && drag.pending_visible_rect.is_none() {
                return false;
            }
            if now.duration_since(drag.last_flush_at) >= DRAG_CONFIGURE_THROTTLE {
                drag.pending_visible_rect = Some(next_visible);
                drag.next_flush_deadline = None;
                true
            } else {
                drag.pending_visible_rect = Some(next_visible);
                if drag.next_flush_deadline.is_none() {
                    drag.next_flush_deadline = Some(drag.last_flush_at + DRAG_CONFIGURE_THROTTLE);
                }
                false
            }
        });
        if should_flush_now {
            self.flush_pending_drag_configure(now);
        }
    }

    fn flush_pending_drag_configure(&mut self, now: Instant) {
        let Some((win, visible)) = self.active_drag.as_mut().and_then(|drag| {
            drag.next_flush_deadline = None;
            let rect = drag.pending_visible_rect.take()?;
            drag.last_visible_rect = rect;
            drag.last_flush_at = now;
            Some((drag.window, rect))
        }) else {
            return;
        };
        self.apply_drag_visible_rect(win, visible);
    }

    fn apply_drag_visible_rect(&mut self, win: Window, visible: Rect) {
        let Some(tracked) = self.tracked.get_mut(&win) else {
            return;
        };
        let (ox, oy, ow, oh) = tracked.gtk_frame_extents.expand_visible_rect(
            visible.x,
            visible.y,
            visible.width,
            visible.height,
        );
        let aux = ConfigureWindowAux::new()
            .x(ox)
            .y(oy)
            .width(ow)
            .height(oh)
            .border_width(0);
        let _ = self.conn.configure_window(win, &aux);
        tracked.last_enforced_outer_rect = Rect::new(
            ox,
            oy,
            i32::try_from(ow).unwrap_or(visible.width),
            i32::try_from(oh).unwrap_or(visible.height),
        );
        tracked.last_observed_visible_rect = visible;
        let _ = self.conn.flush();
    }

    fn handle_drag_button_release(&mut self, button: u8, pointer: Point) {
        if self
            .active_drag
            .as_ref()
            .is_some_and(|d| d.initiating_button == button)
        {
            self.finish_active_drag(pointer);
        }
    }

    fn finish_active_drag(&mut self, pointer: Point) {
        let Some(drag) = self.active_drag.take() else {
            return;
        };
        let final_visible = compute_moveresize_rect(
            drag.direction,
            drag.start_visible_rect,
            drag.start_pointer,
            pointer,
        );
        self.apply_drag_visible_rect(drag.window, final_visible);
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
        self.emit(PlatformEvent::UserDragEnded {
            move_only: false,
            handle: PlatformWindowHandle(u64::from(drag.window)),
            final_rect: final_visible,
            pointer: Some(pointer),
            at: self.now_sim(),
        });
    }

    fn cancel_active_drag(&mut self, restore_geometry: bool, emit_drag_ended: bool) {
        let Some(drag) = self.active_drag.take() else {
            return;
        };
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        if restore_geometry
            && let Some(t) = self.tracked.get_mut(&drag.window)
            && !t.is_hidden
            && !t.is_minimized
        {
            let Some(_guard) =
                WindowGrab::verified(&self.conn, &self.atoms, drag.window, t.lifetime)
            else {
                return;
            };
            // Re-expand `start_visible_rect` through live `_GTK_FRAME_EXTENTS` in case
            // GTK shadow extents changed mid-drag (`L4`).
            let vis = drag.start_visible_rect;
            let (ox, oy, ow, oh) = t
                .gtk_frame_extents
                .expand_visible_rect(vis.x, vis.y, vis.width, vis.height);
            let aux = ConfigureWindowAux::new()
                .x(ox)
                .y(oy)
                .width(ow)
                .height(oh)
                .border_width(0);
            let _ = self.conn.configure_window(drag.window, &aux);
            t.last_enforced_outer_rect = Rect::new(
                ox,
                oy,
                i32::try_from(ow).unwrap_or(drag.start_outer_rect.width),
                i32::try_from(oh).unwrap_or(drag.start_outer_rect.height),
            );
            t.last_observed_visible_rect = vis;
        }
        let _ = self.conn.flush();
        if emit_drag_ended {
            self.emit(PlatformEvent::UserDragEnded {
                move_only: false,
                handle: PlatformWindowHandle(u64::from(drag.window)),
                final_rect: drag.start_visible_rect,
                pointer: None,
                at: self.now_sim(),
            });
        }
    }

    fn apply_fullscreen_transition(&mut self, win: Window, enable: bool, emit_event: bool) {
        if self.tracked.get(&win).is_some_and(|t| t.is_minimized) {
            if enable {
                set_net_wm_state_atom(
                    &self.conn,
                    &self.atoms,
                    win,
                    self.atoms._NET_WM_STATE_FULLSCREEN,
                    false,
                );
            }
            return;
        }
        if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
            self.cancel_active_drag(false, false);
        }
        let Some((anchor_rect, is_hidden, is_minimized)) = self.tracked.get_mut(&win).map(|t| {
            t.is_fullscreen = enable;
            (t.last_observed_visible_rect, t.is_hidden, t.is_minimized)
        }) else {
            return;
        };
        set_net_wm_state_atom(
            self.conn.as_ref(),
            &self.atoms,
            win,
            self.atoms._NET_WM_STATE_FULLSCREEN,
            enable,
        );
        // Never configure or raise a hidden/minimized window onto the screen (`C1`).
        if enable && !is_hidden && !is_minimized {
            // Resize fullscreen X11 window to its monitor's full `rect` above docks (`M2`).
            if let Some(mon_rect) = self.monitor_rect_for_window(anchor_rect) {
                let aux = ConfigureWindowAux::new()
                    .x(mon_rect.x)
                    .y(mon_rect.y)
                    .width(u32::from(clamp_u16_dim(mon_rect.width)))
                    .height(u32::from(clamp_u16_dim(mon_rect.height)))
                    .border_width(0)
                    .stack_mode(StackMode::ABOVE);
                let _ = self.conn.configure_window(win, &aux);
                if let Some(t) = self.tracked.get_mut(&win) {
                    t.last_enforced_outer_rect = mon_rect;
                    t.last_observed_visible_rect = mon_rect;
                }
            }
        }
        let _ = self.conn.flush();
        if emit_event {
            self.emit(PlatformEvent::WindowStateChanged {
                handle: PlatformWindowHandle(u64::from(win)),
                is_native_fullscreen: Some(enable),
                is_minimized: None,
                is_app_hidden: None,
                at: self.now_sim(),
            });
        }
    }

    fn monitor_rect_for_window(&self, win_rect: Rect) -> Option<Rect> {
        let cx = win_rect.x.saturating_add(win_rect.width / 2);
        let cy = win_rect.y.saturating_add(win_rect.height / 2);
        self.cached_monitors
            .iter()
            .find(|m| {
                cx >= m.rect.x && cx < m.rect.right() && cy >= m.rect.y && cy < m.rect.bottom()
            })
            .or_else(|| self.cached_monitors.iter().find(|m| m.is_primary))
            .or_else(|| self.cached_monitors.first())
            .map(|m| m.rect)
    }

    /// Called after a checked `GrabServer` round trip. Every earlier destruction
    /// has now reached this connection, even if it is buffered behind the
    /// request. Preserve FIFO order and never dispatch events inside the grab.
    fn map_request_current(&mut self, win: Window) -> bool {
        let invalidates = |event: &Event| {
            event.server_generated()
                && matches!(event,
            Event::DestroyNotify(e) if e.window == win)
        };
        if self.queued_events.iter().any(|(e, _)| invalidates(e)) {
            return false;
        }
        // Limit work per grab. X11 will not retry a redirected request.
        while self.queued_events.len() < 4096 {
            match self.conn.poll_for_event_with_sequence() {
                Ok(Some(pair)) => {
                    let stale = invalidates(&pair.0);
                    self.queued_events.push_back(pair);
                    if stale {
                        return false;
                    }
                }
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
        self.deferred_maps.insert(win);
        false
    }

    fn handle_settings_map_request(
        &mut self,
        win: Window,
        info: &InspectedX11Window,
        guard: WindowGrab<'_>,
    ) {
        let track_settings = is_normal_settings_x11_window(info);
        if track_settings {
            self.settings_window = Some((win, info.pid));
        }
        let _ = self.conn.map_window(win);
        drop(guard);
        if track_settings {
            self.activate_settings_x11_window(win);
        }
        if info.strut.is_some() {
            self.refresh_monitors_and_emit(self.topology_epoch);
        }
    }

    fn handle_map_request(&mut self, win: Window) {
        self.deferred_maps.remove(&win);
        if win == self.ownership.wm_check_win {
            return;
        }
        let fresh = random_lifetime().ok();
        let conn = Arc::clone(&self.conn);
        let Some(guard) = WindowGrab::acquire(&conn) else {
            return;
        };
        if !self.map_request_current(win)
            || self
                .tracked
                .get(&win)
                .is_some_and(|t| read_lifetime(&conn, &self.atoms, win) != Ok(Some(t.lifetime)))
        {
            return;
        }
        // A mutable type or strut cannot supersede an existing visibility owner.
        if let Some(existing) = self.tracked.get(&win) {
            if existing.is_minimized {
                drop(guard);
                if self.wm_active {
                    // Minimized window requested map -> route through Brain Lane 2 so unminimize +
                    // focus stay consistent (`C2`, `C3`).
                    self.emit(PlatformEvent::ExternalActivateWindowRequested {
                        handle: PlatformWindowHandle(u64::from(win)),
                        at: self.now_sim(),
                    });
                } else {
                    self.unminimize_x11_window_directly(win);
                }
                return;
            }
            if existing.is_hidden {
                // Hidden window on inactive workspace requested map -> never leak onscreen behind
                // Brain's back; flag `_NET_WM_STATE_DEMANDS_ATTENTION` cleanly (`H4`).
                set_net_wm_state_atom(
                    self.conn.as_ref(),
                    &self.atoms,
                    win,
                    self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                    true,
                );
                let _ = self.conn.flush();
                return;
            }
            let _ = self.conn.map_window(win);
            let _ = self.conn.flush();
            return;
        }
        let Ok(info) = inspect_window(self.conn.as_ref(), &self.screen, &self.atoms, win) else {
            return;
        };
        let is_dock = info.snapshot.window_types.contains(&X11WindowType::Dock);
        if is_dock || info.strut.is_some() {
            self.dock_windows.insert(win);
            let _ = self.conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            );
            if let Some(strut) = info.strut {
                self.dock_struts.insert(win, strut);
                self.topology_epoch = self.topology_epoch.saturating_add(1);
            }
        }
        // Leave Settings untracked so its ConfigureRequests pass through.
        if is_settings_window(&self.settings_pid, info.pid) {
            self.handle_settings_map_request(win, &info, guard);
            return;
        }
        if !is_managed_decision(info.classification.base_decision) {
            let _ = self.conn.map_window(win);
            drop(guard);
            if info.strut.is_some() {
                self.refresh_monitors_and_emit(self.topology_epoch);
            }
            return;
        }
        // Newly mapped window: ALWAYS force `is_hidden = false` regardless of stale `IconicState` (`H4`).
        // Unlike startup/takeover, a client can withdraw and re-map this
        // same XID with the old property still installed.
        let lifetime = fresh.and_then(|n| {
            let token = lifetime_words(n);
            if read_lifetime(&self.conn, &self.atoms, win).ok()? == Some(token) {
                return None;
            }
            replace_lifetime(&self.conn, &self.atoms, win, token)
        });
        let Some(lifetime) = lifetime else {
            let _ = self.conn.map_window(win);
            let _ = self.conn.flush();
            return;
        };
        let (mut tracked, mut creation) =
            register_inspected_window(self.conn.as_ref(), &self.atoms, &info, true, true, lifetime);
        let _ = self.conn.map_window(win);
        drop(guard);
        creation.process_start_time = read_proc_start_time(info.pid).unwrap_or(0);
        tracked.identity.1 = creation.process_start_time;
        self.tracked.insert(win, tracked);
        self.publish_tracked_client_lists();
        let _ = self.conn.flush();

        self.emit(PlatformEvent::X11WindowCreated {
            lifetime,
            info: Box::new(creation),
            at: self.now_sim(),
        });
    }

    fn handle_map_notify(&mut self, win: Window) {
        if win == self.ownership.wm_check_win || self.tracked.contains_key(&win) {
            return;
        }
        // Handle both previously tracked auto-hide docks AND newly mapped `override_redirect`
        // bars/panels (`v0.4.0 M2`).
        let (root_w, root_h) = self.root_dimensions();
        if let Some(strut) = read_window_strut(self.conn.as_ref(), win, &self.atoms, root_w, root_h)
        {
            if self.dock_windows.insert(win) {
                let _ = self.conn.change_window_attributes(
                    win,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                );
            }
            if self.dock_struts.insert(win, strut) != Some(strut) {
                self.topology_epoch = self.topology_epoch.saturating_add(1);
                let epoch = self.topology_epoch;
                self.refresh_monitors_and_emit(epoch);
            }
        }
    }

    fn root_dimensions(&self) -> (u32, u32) {
        self.conn
            .get_geometry(self.screen.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(
                (
                    u32::from(self.screen.width_in_pixels),
                    u32::from(self.screen.height_in_pixels),
                ),
                |g| (u32::from(g.width), u32::from(g.height)),
            )
    }

    fn handle_configure_request(&mut self, ev: &ConfigureRequestEvent) {
        let is_actively_dragged = self
            .active_drag
            .as_ref()
            .is_some_and(|d| d.window == ev.window);
        if let Some(tracked) = self.tracked.get_mut(&ev.window) {
            if !tracked.is_floating || tracked.is_fullscreen || is_actively_dragged {
                // Tiling/fullscreen window: reject geometry mutation and send mandatory ICCCM §4.1.5
                // synthetic `ConfigureNotify` with WM's authoritative geometry!
                send_synthetic_configure_notify(
                    self.conn.as_ref(),
                    ev.window,
                    tracked.last_enforced_outer_rect,
                );
                let _ = self.conn.flush();
                return;
            }
            let aux = ConfigureWindowAux::from_configure_request(ev).border_width(0);
            let _ = self.conn.configure_window(ev.window, &aux);
            let _ = self.conn.flush();
            if let Some(geom) = self
                .conn
                .get_geometry(ev.window)
                .ok()
                .and_then(|c| c.reply().ok())
            {
                let outer = Rect::new(
                    i32::from(geom.x),
                    i32::from(geom.y),
                    i32::from(geom.width),
                    i32::from(geom.height),
                );
                let (vx, vy, vw, vh) = tracked.gtk_frame_extents.inset_outer_rect(
                    outer.x,
                    outer.y,
                    outer.width,
                    outer.height,
                );
                let visible = Rect::new(vx, vy, vw, vh);
                tracked.last_enforced_outer_rect = outer;
                tracked.last_observed_visible_rect = visible;
                self.emit(PlatformEvent::WindowGeometryObserved {
                    handle: PlatformWindowHandle(u64::from(ev.window)),
                    rect: visible,
                    left_mouse_down: false,
                    at: self.now_sim(),
                });
            }
            return;
        }
        // Unmanaged window (e.g., dock/panel): honor ConfigureRequest transparently.
        let aux = ConfigureWindowAux::from_configure_request(ev);
        let _ = self.conn.configure_window(ev.window, &aux);
        let _ = self.conn.flush();
    }

    fn handle_unmap_notify(&mut self, win: Window, server_generated: bool, seq: u64) {
        // Auto-hiding docks unmap without destroying; remove their strut immediately (`M1`, `M2`).
        if self.dock_struts.remove(&win).is_some() {
            self.topology_epoch = self.topology_epoch.saturating_add(1);
            let epoch = self.topology_epoch;
            self.refresh_monitors_and_emit(epoch);
            if !self.tracked.contains_key(&win) {
                return;
            }
        }
        let Some(tracked) = self.tracked.get_mut(&win) else {
            return;
        };
        // Real server-generated UnmapNotify from our own workspace hide/minimize -> absorb ONLY if
        // its sequence number is `>=` the oldest recorded `unmap_window` request (`M5`)!
        if server_generated
            && let Some(&expected_seq) = tracked.ignore_unmap_seqs.front()
            && seq >= expected_seq
        {
            let _ = tracked.ignore_unmap_seqs.pop_front();
            return;
        }
        // Synthetic `SendEvent` (ICCCM §4.1.4 `XWithdrawWindow`) OR client-initiated unmap ->
        // ALWAYS unmanage immediately even while hidden!
        self.unmanage_window(win, true);
    }

    fn handle_destroy_notify(&mut self, win: Window) {
        if self.settings_window.is_some_and(|(w, _)| w == win) {
            self.settings_window = None;
        }
        if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
            self.cancel_active_drag(false, false);
        }
        if self.pending_globally_active.is_some_and(|p| p.win == win) {
            self.clear_pending_globally_active(None);
        }
        self.dock_windows.remove(&win);
        if self.dock_struts.remove(&win).is_some() {
            self.topology_epoch = self.topology_epoch.saturating_add(1);
            let epoch = self.topology_epoch;
            self.refresh_monitors_and_emit(epoch);
        }
        if self.tracked.contains_key(&win) {
            self.unmanage_window(win, false);
        }
    }

    fn unmanage_window(&mut self, win: Window, set_withdrawn: bool) {
        self.deferred_maps.remove(&win);
        if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
            self.cancel_active_drag(false, false);
        }
        let Some(departing) = self.tracked.remove(&win) else {
            return;
        };
        if self.focused_win == Some(win) {
            self.focused_win = None;
        }
        if self.pending_globally_active.is_some_and(|p| p.win == win) {
            self.clear_pending_globally_active(None);
        }
        if let Some(_guard) = set_withdrawn
            .then(|| WindowGrab::verified(&self.conn, &self.atoms, win, departing.lifetime))
            .flatten()
        {
            set_wm_state(self.conn.as_ref(), &self.atoms, win, WM_STATE_WITHDRAWN);
            set_net_wm_state_hidden(self.conn.as_ref(), &self.atoms, win, false);
            let _ = self.conn.delete_property(win, self.atoms._NET_WM_DESKTOP);
        }
        self.publish_tracked_client_lists();
        let _ = self.conn.flush();
        self.emit(PlatformEvent::X11WindowDestroyed {
            lifetime: departing.quarantined_from.unwrap_or(departing.lifetime),
            handle: PlatformWindowHandle(u64::from(win)),
            at: self.now_sim(),
        });
    }

    fn handle_property_notify(&mut self, win: Window, atom: u32) {
        if atom == self.atoms._NET_WM_STRUT_PARTIAL || atom == self.atoms._NET_WM_STRUT {
            // Never let managed windows inject dock struts (`v0.4.0 M2`).
            if self.tracked.contains_key(&win) {
                return;
            }
            let is_viewable = self
                .conn
                .get_window_attributes(win)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == MapState::VIEWABLE);
            let changed = if is_viewable {
                let (root_w, root_h) = self.root_dimensions();
                let new_strut =
                    read_window_strut(self.conn.as_ref(), win, &self.atoms, root_w, root_h);
                match new_strut {
                    Some(s) => {
                        self.dock_windows.insert(win);
                        self.dock_struts.insert(win, s) != Some(s)
                    }
                    None => self.dock_struts.remove(&win).is_some(),
                }
            } else {
                self.dock_struts.remove(&win).is_some()
            };
            if changed {
                self.topology_epoch = self.topology_epoch.saturating_add(1);
                let epoch = self.topology_epoch;
                self.refresh_monitors_and_emit(epoch);
            }
            return;
        }
        if win == self.screen.root && atom == self.atoms.RESOURCE_MANAGER {
            self.topology_epoch = self.topology_epoch.saturating_add(1);
            let epoch = self.topology_epoch;
            self.refresh_monitors_and_emit(epoch);
            return;
        }
        if !self.tracked.contains_key(&win) {
            return;
        }
        if atom == self.atoms._NET_WM_NAME || atom == self.atoms.WM_NAME {
            if let Some(title) = read_window_name(self.conn.as_ref(), win, &self.atoms) {
                self.emit(PlatformEvent::WindowTitleChanged {
                    handle: PlatformWindowHandle(u64::from(win)),
                    title,
                    at: self.now_sim(),
                });
            }
        } else if atom == self.atoms._GTK_FRAME_EXTENTS {
            let ext = read_gtk_frame_extents(self.conn.as_ref(), win, &self.atoms);
            let is_dragged = self.active_drag.as_ref().is_some_and(|d| d.window == win);
            if let Some(t) = self.tracked.get_mut(&win)
                && t.gtk_frame_extents != ext
            {
                t.gtk_frame_extents = ext;
                if !t.is_hidden && !t.is_minimized && !t.is_fullscreen && !is_dragged {
                    // Re-expand visible rect immediately so GTK3/GTK4 shadow updates never
                    // leave stale 20-30px gaps around tiled windows (`M3`).
                    let vis = t.last_observed_visible_rect;
                    let (ox, oy, ow, oh) =
                        ext.expand_visible_rect(vis.x, vis.y, vis.width, vis.height);
                    let aux = ConfigureWindowAux::new()
                        .x(ox)
                        .y(oy)
                        .width(ow)
                        .height(oh)
                        .border_width(0);
                    let _ = self.conn.configure_window(win, &aux);
                    t.last_enforced_outer_rect = Rect::new(
                        ox,
                        oy,
                        i32::try_from(ow).unwrap_or(vis.width),
                        i32::try_from(oh).unwrap_or(vis.height),
                    );
                    let _ = self.conn.flush();
                }
            }
        } else if atom == self.atoms._NET_WM_STATE {
            let state = read_net_wm_state(self.conn.as_ref(), win, &self.atoms);
            let changed = self
                .tracked
                .get(&win)
                .is_some_and(|t| t.is_fullscreen != state.fullscreen);
            if changed {
                self.apply_fullscreen_transition(win, state.fullscreen, true);
            }
        }
    }

    fn handle_x11_error(&mut self, seq: u64, kind: ErrorKind) {
        let Some(op) = self.pending_ops.remove(&seq) else {
            return;
        };
        // Only treat genuine `BadWindow` / `BadDrawable` as `WindowGone`; never drop live windows
        // on non-fatal `BadMatch` / `BadValue` (`C4`).
        if !matches!(kind, ErrorKind::Window | ErrorKind::Drawable) {
            return;
        }
        let (handle, tx_gen) = match op {
            PendingX11Op::ShowMove { handle, tx_gen } | PendingX11Op::Hide { handle, tx_gen } => {
                (handle, tx_gen)
            }
        };
        if let Some(win) = handle_to_x11_window(handle) {
            if self.active_drag.as_ref().is_some_and(|d| d.window == win) {
                self.cancel_active_drag(false, false);
            }
            if self.pending_globally_active.is_some_and(|p| p.win == win) {
                self.clear_pending_globally_active(None);
            }
            self.tracked.remove(&win);
            if self.focused_win == Some(win) {
                self.focused_win = None;
            }
            self.publish_tracked_client_lists();
        }
        self.emit(PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::WindowGone { handle, tx_gen },
            at: self.now_sim(),
        });
    }

    fn refresh_monitors_and_emit(&mut self, epoch: u64) {
        if self.active_drag.is_some() {
            self.cancel_active_drag(true, true);
        }
        let struts: Vec<X11StrutPartial> = self.dock_struts.values().copied().collect();
        let monitors = query_monitors(self.conn.as_ref(), &self.screen, &self.atoms, &struts);
        self.cached_monitors.clone_from(&monitors);
        self.emit(PlatformEvent::MonitorTopologyChanged { epoch, monitors });
    }

    fn publish_tracked_client_lists(&self) {
        let list: Vec<Window> = self.tracked.keys().copied().collect();
        publish_client_lists(self.conn.as_ref(), self.screen.root, &self.atoms, &list);
    }

    fn restore_extra_entries(
        &self,
        entries: &[RecoveryEntry],
        to_remap: &[Window],
        summary: &mut RestoreSummary,
    ) {
        for entry in entries {
            if !matches!(
                entry.hide_method,
                HideMethod::X11Unmap | HideMethod::X11UnmapMarked(_)
            ) {
                continue;
            }
            let Some(win) = handle_to_x11_window(entry.handle).filter(|&w| !self.quarantined(w))
            else {
                summary.failed += 1;
                continue;
            };
            if !to_remap.contains(&win)
                || self
                    .tracked
                    .get(&win)
                    .is_none_or(|t| entry.hide_method != HideMethod::X11UnmapMarked(t.lifetime))
            {
                restore_entry(
                    &self.conn,
                    &self.atoms,
                    win,
                    entry,
                    summary,
                    ReplayAuthority::Standalone,
                );
            }
        }
    }

    fn restore_hidden_and_teardown(
        &mut self,
        extra_entries: &[RecoveryEntry],
        from_selection_clear: bool,
    ) -> RestoreSummary {
        if self.active_drag.is_some() {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            self.active_drag = None;
        }
        let _ = self.conn.ungrab_key(
            x11rb::protocol::xproto::Grab::ANY,
            self.screen.root,
            ModMask::ANY,
        );
        // Standalone clean exit remaps BOTH workspace-hidden and WM-minimized windows (`C2`, `H3`).
        let to_remap: Vec<Window> = self
            .tracked
            .values()
            .filter(|t| {
                t.quarantined_from.is_none()
                    && (t.is_hidden || (!from_selection_clear && t.is_minimized))
            })
            .map(|t| t.window)
            .collect();
        let mut summary = RestoreSummary::default();
        self.restore_extra_entries(extra_entries, &to_remap, &mut summary);
        for &win in self.tracked.keys() {
            ungrab_click_to_focus(self.conn.as_ref(), win);
        }

        for win in to_remap {
            let lifetime = self.tracked[&win].lifetime;
            let Some(_guard) = WindowGrab::verified(&self.conn, &self.atoms, win, lifetime) else {
                summary.failed += 1;
                continue;
            };
            let attrs = self
                .conn
                .get_window_attributes(win)
                .map_err(ReplyError::from)
                .and_then(x11rb::cookie::Cookie::reply);
            if crate::icccm::restore_map_state(attrs, &mut summary).is_none() {
                continue;
            }
            if set_visibility(&self.conn, &self.atoms, win, false).is_some()
                && crate::icccm::map_and_verify(&self.conn, win)
            {
                summary.restored += 1;
            } else {
                summary.failed += 1;
            }
        }

        // Release root SubstructureRedirect. Delete root EWMH properties ONLY on clean standalone
        // exit while we still own `WM_S{n}` — NEVER clobber an incoming WM on `SelectionClear` (`H3`).
        let _ = self.conn.change_window_attributes(
            self.screen.root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
        );
        if !from_selection_clear {
            let still_owner = self
                .conn
                .get_selection_owner(self.ownership.wm_selection_atom)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.owner == self.ownership.wm_check_win);
            if still_owner {
                for prop in [
                    self.atoms._NET_SUPPORTING_WM_CHECK,
                    self.atoms._NET_SUPPORTED,
                    self.atoms._NET_ACTIVE_WINDOW,
                    self.atoms._NET_CLIENT_LIST,
                    self.atoms._NET_CLIENT_LIST_STACKING,
                    self.atoms._NET_NUMBER_OF_DESKTOPS,
                    self.atoms._NET_DESKTOP_NAMES,
                    self.atoms._NET_CURRENT_DESKTOP,
                    self.atoms._NET_WORKAREA,
                ] {
                    let _ = self.conn.delete_property(self.screen.root, prop);
                }
            }
        }
        // `.check()` ensures the X server processes `DestroyWindow(wm_check_win)` synchronously
        // BEFORE the worker exits (prevents `--replace` handoff races, `H3`).
        if let Ok(cookie) = self.conn.destroy_window(self.ownership.wm_check_win) {
            let _ = cookie.check();
        }
        let _ = self.conn.flush();
        summary
    }
}
