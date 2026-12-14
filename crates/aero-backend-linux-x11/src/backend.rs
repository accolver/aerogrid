//! Single-threaded pure-Rust X11 I/O worker implementing [`PlatformBackend`] (`TDD.md §8.2`).

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aero_classify::WindowDecision;
use aero_classify::x11::{X11FocusModel, X11GtkFrameExtents, X11StrutPartial, X11WindowType};
use aero_platform::{
    ApplyOutcome, BackendCapabilities, CommandToken, CompiledKeymap, FocusOp, HideMethod,
    MonitorInfo, PlatformBackend, PlatformError, PlatformEvent, PlatformWindowHandle, Point,
    RecoveryEntry, Rect, RestoreSummary, RpcPayload, SimInstant, VolumeOp, WindowCreationInfo,
    WindowHideOp, WindowShowMoveOp,
};
use thiserror::Error;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::xproto::{
    Allow, AtomEnum, ButtonIndex, ChangeWindowAttributesAux, ClientMessageEvent,
    ConfigureRequestEvent, ConfigureWindowAux, ConnectionExt as XprotoExt, EventMask, GrabMode,
    Keycode, MapState, Mapping, ModMask, NotifyDetail, NotifyMode, Screen, StackMode, Timestamp,
    Window,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::atoms::{X11Atoms, intern_all_atoms, intern_wm_selection_atom};
use crate::icccm::{
    IcccmFocusResult, InspectedX11Window, WM_STATE_ICONIC, WM_STATE_NORMAL, WM_STATE_WITHDRAWN,
    WmOwnership, acquire_wm_ownership, apply_icccm_focus, clamp_i16, close_x11_window,
    format_x11_debug_info, handle_to_x11_window, inspect_window, is_managed_decision,
    poll_event_with_seq_before_deadline, publish_client_lists, read_gtk_frame_extents,
    read_net_wm_state, read_proc_start_time, read_window_name, read_window_strut,
    read_wm_protocols, send_synthetic_configure_notify, set_net_active_window,
    set_net_wm_state_atom, set_net_wm_state_hidden, set_wm_state,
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
pub struct X11Config {
    pub display: Option<String>,
    pub replace: bool,
    pub force_replace_de: bool,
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
    },
    HideAndFocus {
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
    AdjustVolume {
        token: CommandToken,
    },
    SetLoginItem {
        token: CommandToken,
        enabled: bool,
    },
    SetNativeWindowState {
        token: CommandToken,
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
}

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
struct TrackedWindow {
    window: Window,
    is_floating: bool,
    is_hidden: bool,
    /// Sequence numbers of our own `unmap_window` requests awaiting server-generated `UnmapNotify`
    /// (`M5`: prevents earlier client-initiated unmaps from being absorbed by a queued hide!).
    ignore_unmap_seqs: VecDeque<u64>,
    focus_model: X11FocusModel,
    supports_delete: bool,
    gtk_frame_extents: X11GtkFrameExtents,
    last_enforced_outer_rect: Rect,
    last_observed_visible_rect: Rect,
    is_fullscreen: bool,
}

/// Startup bundle returned by [`X11Backend::connect_and_start`].
#[derive(Debug)]
pub struct X11StartResult {
    pub backend: Arc<X11Backend>,
    pub monitors: Vec<MonitorInfo>,
    pub adopted_windows: Vec<WindowCreationInfo>,
    pub initial_pointer: Option<Point>,
}

struct AdoptionSnapshot {
    tracked: BTreeMap<Window, TrackedWindow>,
    dock_windows: BTreeSet<Window>,
    dock_struts: BTreeMap<Window, X11StrutPartial>,
    adopted: Vec<WindowCreationInfo>,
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
    teardown_summary: Arc<Mutex<Option<RestoreSummary>>>,
    worker_done_rx: Mutex<Option<mpsc::Receiver<()>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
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
        let _ = select_randr_events(conn.as_ref(), screen.root);
        let _ = enable_xkb_events(conn.as_ref());

        let live_keymap = X11Keymap::load_live(conn.as_ref());
        let (grabs, _init_warnings) = ActiveX11Grabs::apply(
            conn.as_ref(),
            screen.root,
            &live_keymap,
            &cfg.initial_keymap,
            cfg.use_physical_preset,
        );

        let AdoptionSnapshot {
            tracked,
            dock_windows,
            dock_struts,
            adopted,
        } = adopt_existing_windows(conn.as_ref(), &screen, &atoms, ownership.wm_check_win)?;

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
        let teardown_summary = Arc::new(Mutex::new(None));
        let (done_tx, done_rx) = mpsc::sync_channel(1);

        let worker_state = X11Worker {
            conn: Arc::clone(&conn),
            screen,
            atoms,
            ownership,
            use_physical_preset: cfg.use_physical_preset,
            live_keymap,
            active_keymap: Arc::new(cfg.initial_keymap),
            grabs,
            tracked,
            dock_windows,
            dock_struts,
            cached_monitors: monitors.clone(),
            focused_win: None,
            pending_globally_active: None,
            held_keys: HashSet::new(),
            last_warp_seq: 0,
            topology_epoch: 1,
            randr_debounce_deadline: None,
            pending_ops: BTreeMap::new(),
            queued_events: VecDeque::new(),
            commands: Arc::clone(&commands),
            wakeup_pending: Arc::clone(&wakeup_pending),
            #[cfg(unix)]
            wake_rx,
            stopped: Arc::clone(&stopped),
            teardown_summary: Arc::clone(&teardown_summary),
            done_tx,
            event_sink,
            started_at: cfg.clock_origin.unwrap_or_else(Instant::now),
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
            teardown_summary,
            worker_done_rx: Mutex::new(Some(done_rx)),
            worker: Mutex::new(Some(handle)),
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
    }

    /// Joins the X11 worker thread after clean shutdown, strictly bounded by `timeout` (`M4`).
    pub fn shutdown_and_join(&self, timeout: Duration) -> RestoreSummary {
        let summary = self.restore_all_windows_blocking(&[], timeout);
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
        if exited_in_time {
            if let Ok(mut guard) = self.worker.lock() {
                if let Some(handle) = guard.take() {
                    let _ = handle.join();
                }
            }
        }
        summary
    }

    fn enqueue(&self, cmd: X11Command) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.commands.lock() {
            if guard.len() >= MAX_X11_COMMANDS {
                // Bounded queue (`AGENTS.md §5.2`, `M4`): evict the oldest coalescable layout/warp
                // command first so causal/shutdown commands are never lost.
                if let Some(pos) = guard.iter().position(|c| {
                    matches!(
                        c,
                        X11Command::WarpPointer { .. } | X11Command::ShowAndMove { .. }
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

impl PlatformBackend for X11Backend {
    fn capabilities(&self) -> BackendCapabilities {
        Self::x11_capabilities()
    }

    fn dispatch_show_and_move(&self, _plan_id: u64, ops: Vec<WindowShowMoveOp>) {
        self.enqueue(X11Command::ShowAndMove { ops });
    }

    fn dispatch_hide_and_focus(
        &self,
        _plan_id: u64,
        hides: Vec<WindowHideOp>,
        focus: Option<FocusOp>,
    ) {
        self.enqueue(X11Command::HideAndFocus { hides, focus });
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
        self.enqueue(X11Command::CloseWindow { token, handle });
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

    fn adjust_volume_async(&self, token: CommandToken, _op: VolumeOp) {
        self.enqueue(X11Command::AdjustVolume { token });
    }

    fn set_login_item_async(&self, token: CommandToken, enabled: bool) {
        self.enqueue(X11Command::SetLoginItem { token, enabled });
    }

    fn set_native_window_state_async(
        &self,
        token: CommandToken,
        _handle: PlatformWindowHandle,
        _op: aero_platform::NativeWindowStateOp,
    ) {
        self.enqueue(X11Command::SetNativeWindowState { token });
    }

    fn restore_all_windows_blocking(
        &self,
        entries: &[RecoveryEntry],
        timeout: Duration,
    ) -> RestoreSummary {
        if let Ok(guard) = self.teardown_summary.lock() {
            if let Some(summary) = *guard {
                return summary;
            }
        }
        if self.stopped.load(Ordering::Acquire) {
            return self
                .teardown_summary
                .lock()
                .ok()
                .and_then(|g| *g)
                .unwrap_or(RestoreSummary {
                    restored: 0,
                    failed: entries.len().max(1),
                });
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.enqueue(X11Command::RestoreAndShutdown {
            entries: entries.to_vec(),
            reply_tx: tx,
        });
        if let Ok(summary) = rx.recv_timeout(timeout) {
            summary
        } else {
            // Worker may have just finished SelectionClear teardown concurrently (`C5`).
            if let Ok(guard) = self.teardown_summary.lock() {
                if let Some(summary) = *guard {
                    return summary;
                }
            }
            RestoreSummary {
                restored: 0,
                failed: entries.len().max(1),
            }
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
    wm_check_win: Window,
) -> Result<AdoptionSnapshot, X11Error> {
    conn.grab_server()?.check()?;
    let _grab_guard = ServerGrabGuard { conn };

    let tree = conn.query_tree(screen.root)?.reply()?;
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
            if let Some(strut) = info.strut {
                dock_struts.insert(win, strut);
            }
            // ALWAYS select `PROPERTY_CHANGE` on docks even if strut is set after map (`H7`)!
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            );
        }
        let should_adopt =
            info.map_state == MapState::VIEWABLE || info.wm_state_code == Some(WM_STATE_ICONIC);
        if !should_adopt || !is_managed_decision(info.classification.base_decision) {
            continue;
        }
        let (tw, creation) = register_inspected_window(conn, atoms, &info, true, false);
        tracked.insert(win, tw);
        adopted.push(creation);
    }

    let client_list: Vec<Window> = tracked.keys().copied().collect();
    publish_client_lists(conn, screen.root, atoms, &client_list);
    Ok(AdoptionSnapshot {
        tracked,
        dock_windows,
        dock_struts,
        adopted,
    })
}

fn register_inspected_window(
    conn: &RustConnection,
    atoms: &X11Atoms,
    info: &InspectedX11Window,
    is_unfocused_grab: bool,
    force_visible: bool,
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
    let is_hidden = if force_visible {
        false
    } else {
        info.map_state != MapState::VIEWABLE && info.wm_state_code == Some(WM_STATE_ICONIC)
    };
    let process_start_time = read_proc_start_time(info.pid).unwrap_or(0);
    let tracked = TrackedWindow {
        window: info.window,
        is_floating,
        is_hidden,
        ignore_unmap_seqs: VecDeque::new(),
        focus_model: info.classification.focus_model,
        supports_delete: info.snapshot.supports_wm_delete_window,
        gtk_frame_extents: info.snapshot.gtk_frame_extents,
        last_enforced_outer_rect: info.outer_rect,
        last_observed_visible_rect: info.visible_rect,
        is_fullscreen: info.classification.is_fullscreen,
    };
    let creation = WindowCreationInfo {
        handle: PlatformWindowHandle(u64::from(info.window)),
        pid: info.pid,
        process_start_time,
        app_id: info.app_id.clone(),
        app_name: info.app_name.clone(),
        title: info.title.clone(),
        frame: info.visible_rect,
        is_floating_default: is_floating,
        is_native_fullscreen: info.classification.is_fullscreen,
        is_minimized: false,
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
    conn: Arc<RustConnection>,
    screen: Screen,
    atoms: X11Atoms,
    ownership: WmOwnership,
    use_physical_preset: bool,
    live_keymap: X11Keymap,
    active_keymap: Arc<CompiledKeymap>,
    grabs: ActiveX11Grabs,
    tracked: BTreeMap<Window, TrackedWindow>,
    dock_windows: BTreeSet<Window>,
    dock_struts: BTreeMap<Window, X11StrutPartial>,
    cached_monitors: Vec<MonitorInfo>,
    focused_win: Option<Window>,
    pending_globally_active: Option<PendingGloballyActive>,
    held_keys: HashSet<Keycode>,
    last_warp_seq: u64,
    topology_epoch: u64,
    randr_debounce_deadline: Option<Instant>,
    pending_ops: BTreeMap<u64, PendingX11Op>,
    queued_events: VecDeque<(Event, u64)>,
    commands: Arc<Mutex<VecDeque<X11Command>>>,
    wakeup_pending: Arc<AtomicBool>,
    #[cfg(unix)]
    wake_rx: std::os::unix::net::UnixStream,
    stopped: Arc<AtomicBool>,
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
            if let Event::PropertyNotify(ref pn) = ev {
                if pn.window == self.ownership.wm_check_win && pn.atom == self.atoms._AERO_TIMESTAMP
                {
                    self.advance_timestamp(pn.time);
                    return self.fresh_timestamp();
                }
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

    fn next_timer_timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;
        for cand in [
            self.randr_debounce_deadline,
            self.pending_globally_active.map(|p| p.deadline),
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
        if let Some(deadline) = self.randr_debounce_deadline {
            if now >= deadline {
                self.randr_debounce_deadline = None;
                self.topology_epoch = self.topology_epoch.saturating_add(1);
                let epoch = self.topology_epoch;
                self.refresh_monitors_and_emit(epoch);
            }
        }
        if let Some(pending) = self.pending_globally_active {
            if now >= pending.deadline {
                self.pending_globally_active = None;
                // Client declined `WM_TAKE_FOCUS` within 100 ms -> park focus on `wm_check_win` (`H3`).
                let ts = self.fetch_live_timestamp();
                let _ = apply_icccm_focus(
                    self.conn.as_ref(),
                    self.screen.root,
                    &self.atoms,
                    self.ownership.wm_check_win,
                    None,
                    ts,
                    true,
                );
                let _ = self.conn.flush();
                self.focused_win = None;
                self.emit(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::FocusApplied {
                        focus_gen: pending.focus_gen,
                        target: None,
                    },
                    at: self.now_sim(),
                });
            }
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
            X11Command::ShowAndMove { ops } => self.handle_show_and_move(ops),
            X11Command::HideAndFocus { hides, focus } => self.handle_hide_and_focus(hides, focus),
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
            X11Command::CloseWindow { token, handle } => self.handle_close_window(token, handle),
            X11Command::FetchTitles { token, handles } => self.handle_fetch_titles(token, handles),
            X11Command::DumpDebugInfo { token, handle } => {
                self.handle_dump_debug_info(token, handle);
            }
            X11Command::QueryPointer { token } => self.handle_query_pointer(token),
            X11Command::AdjustVolume { token } => {
                self.emit(PlatformEvent::RpcResult {
                    token,
                    result: Err(PlatformError::CapabilityUnsupported(
                        "Linux PipeWire/PulseAudio volume control lands in v0.5.0".into(),
                    )),
                    at: self.now_sim(),
                });
            }
            X11Command::SetLoginItem { token, enabled } => {
                // Standalone X11 uses `/usr/share/xsessions/aerospace.desktop` (`TDD.md §8.1`).
                self.emit(PlatformEvent::RpcResult {
                    token,
                    result: Ok(RpcPayload::LoginItemUpdated { enabled }),
                    at: self.now_sim(),
                });
            }
            X11Command::SetNativeWindowState { token } => {
                self.emit(PlatformEvent::RpcResult {
                    token,
                    result: Err(PlatformError::CapabilityUnsupported(
                        "Linux X11 native fullscreen/minimize RPC lands in v0.4.0".into(),
                    )),
                    at: self.now_sim(),
                });
            }
            X11Command::RestoreAndShutdown { entries, reply_tx } => {
                let summary = self.restore_hidden_and_teardown(&entries);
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

    fn handle_show_and_move(&mut self, ops: Vec<WindowShowMoveOp>) {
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

            // Dynamically track runtime `layout floating` / `layout tiling` transitions (`H4`).
            tracked.is_floating = op.is_floating;

            let (ox, oy, ow, oh) = tracked.gtk_frame_extents.expand_visible_rect(
                op.target_rect.x,
                op.target_rect.y,
                op.target_rect.width,
                op.target_rect.height,
            );
            let aux = ConfigureWindowAux::new()
                .x(ox)
                .y(oy)
                .width(ow)
                .height(oh)
                .border_width(0);
            if let Ok(cookie) = self.conn.configure_window(win, &aux) {
                self.pending_ops.insert(
                    cookie.sequence_number(),
                    PendingX11Op::ShowMove {
                        handle: op.handle,
                        tx_gen: op.tx_gen,
                    },
                );
            }
            if op.unhide || tracked.is_hidden {
                tracked.is_hidden = false;
                set_wm_state(self.conn.as_ref(), &self.atoms, win, WM_STATE_NORMAL);
                set_net_wm_state_hidden(self.conn.as_ref(), &self.atoms, win, false);
                set_net_wm_state_atom(
                    self.conn.as_ref(),
                    &self.atoms,
                    win,
                    self.atoms._NET_WM_STATE_DEMANDS_ATTENTION,
                    false,
                );
                if let Ok(cookie) = self.conn.map_window(win) {
                    self.pending_ops.insert(
                        cookie.sequence_number(),
                        PendingX11Op::ShowMove {
                            handle: op.handle,
                            tx_gen: op.tx_gen,
                        },
                    );
                }
            }
            tracked.last_enforced_outer_rect = Rect::new(
                ox,
                oy,
                i32::try_from(ow).unwrap_or(op.target_rect.width),
                i32::try_from(oh).unwrap_or(op.target_rect.height),
            );
            tracked.last_observed_visible_rect = op.target_rect;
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

    fn handle_hide_and_focus(&mut self, hides: Vec<WindowHideOp>, focus: Option<FocusOp>) {
        let now = self.now_sim();
        let hiding_wins: Vec<Window> = hides
            .iter()
            .filter_map(|h| handle_to_x11_window(h.handle))
            .collect();
        let hiding_focused = self.focused_win.is_some_and(|fw| hiding_wins.contains(&fw));

        // CRITICAL (`TDD.md §8.2`): ALWAYS transfer focus BEFORE unmapping any outgoing focused
        // window so X11 never runs a revert-to-pointer focus storm!
        let mut defer_focus_applied = false;
        if let Some(focus_op) = focus {
            let target_win = focus_op.target.and_then(handle_to_x11_window);
            match self.transfer_focus_to_window(target_win, focus_op.raise, None, hiding_focused) {
                IcccmFocusResult::PendingGloballyActive(win) => {
                    self.pending_globally_active = Some(PendingGloballyActive {
                        win,
                        focus_gen: focus_op.focus_gen,
                        deadline: Instant::now() + GLOBALLY_ACTIVE_FOCUS_TIMEOUT,
                    });
                    defer_focus_applied = true;
                }
                IcccmFocusResult::Immediate(_) => {
                    self.pending_globally_active = None;
                }
            }
        } else if hiding_focused {
            let _ = self.transfer_focus_to_window(None, false, None, true);
        }

        for hide in hides {
            let Some(win) = handle_to_x11_window(hide.handle) else {
                continue;
            };
            let Some(tracked) = self.tracked.get_mut(&win) else {
                continue;
            };
            if !tracked.is_hidden {
                tracked.is_hidden = true;
                set_wm_state(self.conn.as_ref(), &self.atoms, win, WM_STATE_ICONIC);
                set_net_wm_state_hidden(self.conn.as_ref(), &self.atoms, win, true);
                if let Ok(cookie) = self.conn.unmap_window(win) {
                    let unmap_seq = cookie.sequence_number();
                    tracked.ignore_unmap_seqs.push_back(unmap_seq);
                    self.pending_ops.insert(
                        unmap_seq,
                        PendingX11Op::Hide {
                            handle: hide.handle,
                            tx_gen: hide.tx_gen,
                        },
                    );
                }
            }
            self.emit(PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::Hidden {
                    handle: hide.handle,
                    tx_gen: hide.tx_gen,
                },
                at: now,
            });
        }

        if let Some(focus_op) = focus {
            if !defer_focus_applied {
                self.emit(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::FocusApplied {
                        focus_gen: focus_op.focus_gen,
                        target: focus_op.target,
                    },
                    at: now,
                });
            }
        }
        let _ = self.conn.flush();
    }

    fn transfer_focus_to_window(
        &mut self,
        target_win: Option<Window>,
        raise: bool,
        explicit_ts: Option<Timestamp>,
        park_fallback_if_no_input: bool,
    ) -> IcccmFocusResult {
        if let Some(prev) = self.focused_win {
            if Some(prev) != target_win && self.tracked.contains_key(&prev) {
                grab_click_to_focus(self.conn.as_ref(), prev);
            }
        }
        let ts = explicit_ts.unwrap_or_else(|| self.fetch_live_timestamp());
        if let Some((win, model)) =
            target_win.and_then(|w| self.tracked.get(&w).map(|t| (w, t.focus_model)))
        {
            ungrab_click_to_focus(self.conn.as_ref(), win);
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
            let res = apply_icccm_focus(
                self.conn.as_ref(),
                self.screen.root,
                &self.atoms,
                self.ownership.wm_check_win,
                Some((win, model)),
                ts,
                park_fallback_if_no_input,
            );
            if matches!(res, IcccmFocusResult::Immediate(Some(_))) {
                self.focused_win = Some(win);
            } else if matches!(res, IcccmFocusResult::Immediate(None)) && park_fallback_if_no_input
            {
                self.focused_win = None;
            }
            res
        } else {
            let res = apply_icccm_focus(
                self.conn.as_ref(),
                self.screen.root,
                &self.atoms,
                self.ownership.wm_check_win,
                None,
                ts,
                true,
            );
            self.focused_win = None;
            res
        }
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

    fn handle_close_window(&mut self, token: CommandToken, handle: PlatformWindowHandle) {
        let Some(win) = handle_to_x11_window(handle) else {
            self.emit(PlatformEvent::RpcResult {
                token,
                result: Err(PlatformError::WindowGone),
                at: self.now_sim(),
            });
            return;
        };
        let supports_delete = self.tracked.get(&win).map_or_else(
            || read_wm_protocols(self.conn.as_ref(), win, &self.atoms).1,
            |t| t.supports_delete,
        );
        let ts = self.fetch_live_timestamp();
        let closed = close_x11_window(self.conn.as_ref(), &self.atoms, win, supports_delete, ts);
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
            Some(info) => Ok(RpcPayload::WindowDebugInfo(format_x11_debug_info(&info))),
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

    fn handle_event(&mut self, event: Event, seq: u64) -> bool {
        let server_generated = event.server_generated();
        match event {
            Event::ClientMessage(ev) => self.handle_client_message(&ev),
            Event::MapRequest(ev) => self.handle_map_request(ev.window),
            Event::ConfigureRequest(ev) => self.handle_configure_request(&ev),
            Event::UnmapNotify(ev) => self.handle_unmap_notify(ev.window, server_generated, seq),
            Event::DestroyNotify(ev) => self.handle_destroy_notify(ev.window),
            Event::PropertyNotify(ev) => {
                self.advance_timestamp(ev.time);
                self.handle_property_notify(ev.window, ev.atom);
            }
            Event::KeyPress(ev) => {
                self.advance_timestamp(ev.time);
                let is_repeat = !self.held_keys.insert(ev.detail);
                if let Some((binding_id, repeatable)) =
                    self.grabs.resolve_keypress(ev.detail, u16::from(ev.state))
                {
                    if !is_repeat || repeatable {
                        self.emit(PlatformEvent::HotkeyTriggered {
                            binding_id,
                            at: self.now_sim(),
                        });
                    }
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
                if self.tracked.contains_key(&ev.event) {
                    // Immediately transfer X11 focus + ungrab Button1 on clicked window BEFORE
                    // `AllowEvents(REPLAY_POINTER)` so keyboard input moves to the clicked window
                    // and future clicks aren't frozen (`C3`)!
                    let _ =
                        self.transfer_focus_to_window(Some(ev.event), false, Some(ev.time), false);
                    self.emit(PlatformEvent::WindowFocused {
                        handle: Some(PlatformWindowHandle(u64::from(ev.event))),
                        explicit_user_click: true,
                        at: self.now_sim(),
                    });
                }
            }
            Event::FocusIn(ev) => {
                self.handle_focus_in(ev.event, ev.mode, ev.detail);
            }
            Event::EnterNotify(ev) => {
                self.advance_timestamp(ev.time);
                if ev.mode == NotifyMode::NORMAL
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
                let (grabs, _) = ActiveX11Grabs::apply(
                    self.conn.as_ref(),
                    self.screen.root,
                    &self.live_keymap,
                    self.active_keymap.as_ref(),
                    self.use_physical_preset,
                );
                self.grabs = grabs;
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
                let summary = self.restore_hidden_and_teardown(&[]);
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

    fn handle_focus_in(&mut self, win: Window, mode: NotifyMode, detail: NotifyDetail) {
        if matches!(mode, NotifyMode::GRAB | NotifyMode::UNGRAB)
            || matches!(detail, NotifyDetail::INFERIOR | NotifyDetail::POINTER)
        {
            return;
        }
        if let Some(pending) = self.pending_globally_active {
            if pending.win == win {
                self.pending_globally_active = None;
                self.focused_win = Some(win);
                set_net_active_window(self.conn.as_ref(), self.screen.root, &self.atoms, win);
                let _ = self.conn.flush();
                self.emit(PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::FocusApplied {
                        focus_gen: pending.focus_gen,
                        target: Some(PlatformWindowHandle(u64::from(win))),
                    },
                    at: self.now_sim(),
                });
                return;
            }
        }
        if self.tracked.contains_key(&win) && self.focused_win != Some(win) {
            if let Some(prev) = self.focused_win {
                if self.tracked.contains_key(&prev) {
                    grab_click_to_focus(self.conn.as_ref(), prev);
                }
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

    fn handle_client_message(&mut self, ev: &ClientMessageEvent) {
        if ev.type_ == self.atoms._AERO_WAKEUP {
            return;
        }
        if ev.type_ == self.atoms._NET_WM_STATE && self.tracked.contains_key(&ev.window) {
            let data = ev.data.as_data32();
            let action = data[0];
            let prop1 = data[1];
            let prop2 = data[2];
            if prop1 == self.atoms._NET_WM_STATE_FULLSCREEN
                || prop2 == self.atoms._NET_WM_STATE_FULLSCREEN
            {
                let prev = self
                    .tracked
                    .get(&ev.window)
                    .is_some_and(|t| t.is_fullscreen);
                let next = match action {
                    0 => false,
                    1 => true,
                    2 => !prev,
                    _ => prev,
                };
                self.apply_fullscreen_transition(ev.window, next);
            }
            return;
        }
        if ev.type_ == self.atoms._NET_ACTIVE_WINDOW {
            let data = ev.data.as_data32();
            let source = data[0];
            if let Some(tracked) = self.tracked.get(&ev.window) {
                let is_hidden = tracked.is_hidden;
                if source == 2 {
                    // Pager / panel explicit activation -> focus cleanly (or switch workspace if hidden).
                    if !is_hidden {
                        let _ = self.transfer_focus_to_window(Some(ev.window), true, None, false);
                        let _ = self.conn.flush();
                    }
                    self.emit(PlatformEvent::WindowFocused {
                        handle: Some(PlatformWindowHandle(u64::from(ev.window))),
                        explicit_user_click: true,
                        at: self.now_sim(),
                    });
                } else {
                    // Unsolicited app activation (`source == 1`): mark urgency instead of stealing focus.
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
            let state = ev.data.as_data32()[0];
            if state == WM_STATE_ICONIC {
                self.emit(PlatformEvent::WindowStateChanged {
                    handle: PlatformWindowHandle(u64::from(ev.window)),
                    is_native_fullscreen: None,
                    is_minimized: Some(true),
                    is_app_hidden: None,
                    at: self.now_sim(),
                });
            }
        }
    }

    fn apply_fullscreen_transition(&mut self, win: Window, enable: bool) {
        let Some(t) = self.tracked.get_mut(&win) else {
            return;
        };
        t.is_fullscreen = enable;
        let anchor_rect = t.last_observed_visible_rect;
        set_net_wm_state_atom(
            self.conn.as_ref(),
            &self.atoms,
            win,
            self.atoms._NET_WM_STATE_FULLSCREEN,
            enable,
        );
        if enable {
            // Resize fullscreen X11 window to its monitor's full `rect` above docks (`M2`).
            if let Some(mon_rect) = self.monitor_rect_for_window(anchor_rect) {
                let aux = ConfigureWindowAux::new()
                    .x(mon_rect.x)
                    .y(mon_rect.y)
                    .width(u32::try_from(mon_rect.width.max(1)).unwrap_or(1))
                    .height(u32::try_from(mon_rect.height.max(1)).unwrap_or(1))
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
        self.emit(PlatformEvent::WindowStateChanged {
            handle: PlatformWindowHandle(u64::from(win)),
            is_native_fullscreen: Some(enable),
            is_minimized: None,
            is_app_hidden: None,
            at: self.now_sim(),
        });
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

    fn handle_map_request(&mut self, win: Window) {
        if win == self.ownership.wm_check_win {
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
                let epoch = self.topology_epoch;
                self.refresh_monitors_and_emit(epoch);
            }
        }
        // Always map unmanaged overlays/docks so panels/notifications appear cleanly.
        if !is_managed_decision(info.classification.base_decision) {
            let _ = self.conn.map_window(win);
            let _ = self.conn.flush();
            return;
        }
        if let Some(existing) = self.tracked.get(&win) {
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
        // Newly mapped window: ALWAYS force `is_hidden = false` regardless of stale `IconicState` (`H4`).
        let (tracked, creation) =
            register_inspected_window(self.conn.as_ref(), &self.atoms, &info, true, true);
        self.tracked.insert(win, tracked);
        let _ = self.conn.map_window(win);
        self.publish_tracked_client_lists();
        let _ = self.conn.flush();

        self.emit(PlatformEvent::WindowCreated {
            info: creation,
            at: self.now_sim(),
        });
    }

    fn handle_configure_request(&mut self, ev: &ConfigureRequestEvent) {
        if let Some(tracked) = self.tracked.get_mut(&ev.window) {
            if !tracked.is_floating || tracked.is_fullscreen {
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
        let Some(tracked) = self.tracked.get_mut(&win) else {
            return;
        };
        // Real server-generated UnmapNotify from our own workspace hide -> absorb ONLY if its
        // sequence number is `>=` the oldest recorded `unmap_window` request (`M5`)!
        if server_generated {
            if let Some(&expected_seq) = tracked.ignore_unmap_seqs.front() {
                if seq >= expected_seq {
                    let _ = tracked.ignore_unmap_seqs.pop_front();
                    return;
                }
            }
        }
        // Synthetic `SendEvent` (ICCCM §4.1.4 `XWithdrawWindow`) OR client-initiated unmap ->
        // ALWAYS unmanage immediately even while hidden!
        self.unmanage_window(win, true);
    }

    fn handle_destroy_notify(&mut self, win: Window) {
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
        self.tracked.remove(&win);
        if self.focused_win == Some(win) {
            self.focused_win = None;
        }
        if self.pending_globally_active.is_some_and(|p| p.win == win) {
            self.pending_globally_active = None;
        }
        if set_withdrawn {
            set_wm_state(self.conn.as_ref(), &self.atoms, win, WM_STATE_WITHDRAWN);
            set_net_wm_state_hidden(self.conn.as_ref(), &self.atoms, win, false);
        }
        self.publish_tracked_client_lists();
        let _ = self.conn.flush();
        self.emit(PlatformEvent::WindowDestroyed {
            handle: PlatformWindowHandle(u64::from(win)),
            at: self.now_sim(),
        });
    }

    fn handle_property_notify(&mut self, win: Window, atom: u32) {
        if atom == self.atoms._NET_WM_STRUT_PARTIAL || atom == self.atoms._NET_WM_STRUT {
            let (root_w, root_h) = self
                .conn
                .get_geometry(self.screen.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map_or(
                    (
                        u32::from(self.screen.width_in_pixels),
                        u32::from(self.screen.height_in_pixels),
                    ),
                    |g| (u32::from(g.width), u32::from(g.height)),
                );
            let new_strut = read_window_strut(self.conn.as_ref(), win, &self.atoms, root_w, root_h);
            let changed = match new_strut {
                Some(s) => {
                    self.dock_windows.insert(win);
                    self.dock_struts.insert(win, s) != Some(s)
                }
                None => self.dock_struts.remove(&win).is_some(),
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
            if let Some(t) = self.tracked.get_mut(&win) {
                if t.gtk_frame_extents != ext {
                    t.gtk_frame_extents = ext;
                    if !t.is_hidden && !t.is_fullscreen {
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
            }
        } else if atom == self.atoms._NET_WM_STATE {
            let state = read_net_wm_state(self.conn.as_ref(), win, &self.atoms);
            let changed = self
                .tracked
                .get(&win)
                .is_some_and(|t| t.is_fullscreen != state.fullscreen);
            if changed {
                self.apply_fullscreen_transition(win, state.fullscreen);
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
        let struts: Vec<X11StrutPartial> = self.dock_struts.values().copied().collect();
        let monitors = query_monitors(self.conn.as_ref(), &self.screen, &self.atoms, &struts);
        self.cached_monitors.clone_from(&monitors);
        self.emit(PlatformEvent::MonitorTopologyChanged { epoch, monitors });
    }

    fn publish_tracked_client_lists(&self) {
        let list: Vec<Window> = self.tracked.keys().copied().collect();
        publish_client_lists(self.conn.as_ref(), self.screen.root, &self.atoms, &list);
    }

    fn restore_hidden_and_teardown(&mut self, extra_entries: &[RecoveryEntry]) -> RestoreSummary {
        let _ = self.conn.ungrab_key(
            x11rb::protocol::xproto::Grab::ANY,
            self.screen.root,
            ModMask::ANY,
        );
        let mut to_remap: Vec<Window> = self
            .tracked
            .values()
            .filter(|t| t.is_hidden)
            .map(|t| t.window)
            .collect();
        for entry in extra_entries {
            if matches!(entry.hide_method, HideMethod::X11Unmap) {
                if let Some(win) = handle_to_x11_window(entry.handle) {
                    if !to_remap.contains(&win) {
                        to_remap.push(win);
                    }
                }
            }
        }
        for &win in self.tracked.keys() {
            ungrab_click_to_focus(self.conn.as_ref(), win);
        }

        let mut summary = RestoreSummary::default();
        for win in to_remap {
            if self
                .conn
                .get_window_attributes(win)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_none()
            {
                continue;
            }
            set_wm_state(self.conn.as_ref(), &self.atoms, win, WM_STATE_NORMAL);
            set_net_wm_state_hidden(self.conn.as_ref(), &self.atoms, win, false);
            if self
                .conn
                .map_window(win)
                .ok()
                .and_then(|c| c.check().ok())
                .is_some()
            {
                summary.restored += 1;
            } else {
                summary.failed += 1;
            }
        }

        // Release root SubstructureRedirect and destroy our `wm_check_win` so another WM can take
        // over cleanly (`--replace` / clean shutdown).
        let _ = self.conn.change_window_attributes(
            self.screen.root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
        );
        let _ = self.conn.destroy_window(self.ownership.wm_check_win);
        let _ = self.conn.flush();
        summary
    }
}
