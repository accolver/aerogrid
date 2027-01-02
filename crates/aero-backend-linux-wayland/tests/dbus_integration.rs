#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Live private `dbus-daemon` + `zbus` + UDS integration tests for `aero-backend-linux-wayland`
//! (`TDD.md §8.3, §12.1 L4/L5`).
//!
//! Each test spawns its own isolated `dbus-daemon --session` bound to a private tempdir socket so
//! every test runs concurrently, deterministically, and without touching the host desktop D-Bus.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aero_backend_linux_wayland::WaylandBackendKind;
use aero_backend_linux_wayland::detect::detect_wayland_compositor_on_conn;
use aero_backend_linux_wayland::gnome::{
    GNOME_RECOVERY_DBUS_PATH, GnomeBackend, GnomeBackendConfig, recover_gnome_via_dbus,
};
use aero_backend_linux_wayland::kde::{
    KWIN_BRIDGE_OBJECT_PATH, KdeBackend, KdeBackendConfig, recover_kde_via_kwin_scripting,
};
use aero_backend_linux_wayland::keymap::KGLOBALACCEL_FLAGS_SET_PRESENT_NO_AUTOLOADING;
use aero_backend_linux_wayland::kglobalaccel::{
    KGLOBALACCEL_COMPONENT, KGLOBALACCEL_PATH, KGlobalAccelActionMap, KGlobalAccelKeySeqList,
    cleanup_aerogrid_shortcuts, register_mode_shortcuts, spawn_kglobalaccel_listener,
};
use aero_backend_linux_wayland::lock_watcher::{LockSource, LockStateEmitter, spawn_lock_watchers};
use aero_backend_linux_wayland::protocol::{
    DaemonToGnomeBridge, GnomeBridgeToDaemon, GnomeWindowWire, KWinBridgeEvent,
    KWinEventBatchRequest, KWinPollRequest, KWinPollResponse, KWinWindowWire, WaylandMonitorWire,
};
use aero_backend_linux_wayland::sni_tray::{
    DBUSMENU_OBJECT_PATH, DbusMenuNode, SNI_OBJECT_PATH, SniTrayHandle,
};
use aero_platform::{
    ApplyOutcome, CompiledBinding, CompiledKeymap, FocusOp, HideMethod, KeyModifiers, LogicalKey,
    PhysicalKey, PlatformBackend, PlatformEvent, PlatformWindowHandle, Rect, SimInstant,
    TrayAction, TrayMenuState, WindowHideOp, WindowShowMoveOp,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use zbus::object_server::SignalEmitter;
use zbus::{Proxy, Variant as Value, interface};

mod support;
use support::PrivateDbus;

fn assert_gesture_order(events: &[PlatformEvent], alt: bool, same_tick: bool) {
    let mut trace = Vec::new();
    for event in events {
        match event {
            PlatformEvent::UserDragStarted {
                alt_move_start, at, ..
            } => trace.push((
                if alt_move_start.is_some() {
                    "alt"
                } else {
                    "plain"
                },
                *at,
            )),
            PlatformEvent::BridgeDragCancelled { at } => trace.push(("cancel", *at)),
            PlatformEvent::UserDragEnded { final_rect, at, .. } => {
                assert_eq!(final_rect.x, 77);
                trace.push(("end", *at));
            }
            _ => {}
        }
    }
    assert_eq!(
        trace.iter().map(|t| t.0).collect::<Vec<_>>(),
        ["plain", "cancel", if alt { "alt" } else { "plain" }, "end"]
    );
    if same_tick {
        assert!(trace.iter().all(|t| t.1 == trace[0].1));
    }
}

fn sample_monitor() -> WaylandMonitorWire {
    WaylandMonitorWire {
        id: "mon-0".to_owned(),
        name: "eDP-1".to_owned(),
        is_primary: true,
        rect: Rect::new(0, 0, 1920, 1080),
        work_area: Rect::new(0, 32, 1920, 1048),
        scale_factor: 2.0,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn gnome_accept_fd_pressure() {
    const CHILD: &str = "AEROGRID_ACCEPT_PRESSURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Keep the private bus in the parent so even a stalled child is reaped cleanly.
        let bus = PrivateDbus::start().await;
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "gnome_accept_fd_pressure", "--nocapture"])
            .env(CHILD, &bus.address)
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(15), child.output())
            .await
            .expect("child stalled under descriptor pressure")
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            stderr
                .matches("GNOME bridge accept failed, retrying:")
                .count(),
            2,
            "{stderr}"
        );
        return;
    }
    tokio::time::timeout(
        Duration::from_secs(8),
        exercise_accept_pressure(&std::env::var(CHILD).unwrap()),
    )
    .await
    .expect("GNOME bridge did not recover");
}

fn queue_under_pressure(backend: &GnomeBackend) -> (UnixStream, Vec<std::fs::File>) {
    // No yield on this single-thread runtime between queuing a connection and
    // exhausting the child process's descriptor table: accept must hit EMFILE.
    let next = std::os::unix::net::UnixStream::connect(backend.socket_path()).unwrap();
    next.set_nonblocking(true).unwrap();
    let next = UnixStream::from_std(next).unwrap();
    let mut pressure = Vec::new();
    loop {
        match std::fs::File::open("/dev/null") {
            Ok(fd) => pressure.push(fd),
            Err(err) => {
                assert_eq!(
                    rustix::io::Errno::from_io_error(&err),
                    Some(rustix::io::Errno::MFILE)
                );
                return (next, pressure);
            }
        }
    }
}

async fn pending_close(backend: &GnomeBackend, peer: &mut BufReader<UnixStream>, id: u64) {
    backend.close_window_async(
        aero_platform::CommandToken(id),
        PlatformWindowHandle(7),
        false,
    );
    let mut line = String::new();
    peer.read_line(&mut line).await.unwrap();
    assert!(matches!(serde_json::from_str(&line).unwrap(),
        DaemonToGnomeBridge::CloseWindow { token, window_id: 7 } if token == id));
}

async fn start_drag(
    peer: &mut BufReader<UnixStream>,
    events: &mut tokio::sync::mpsc::Receiver<PlatformEvent>,
) {
    peer.write_all(b"{\"type\":\"Hello\",\"protocol_version\":1}\n")
        .await
        .unwrap();
    assert!(matches!(
        events.recv().await,
        Some(PlatformEvent::BridgeReconnected { .. })
    ));
    for runtime in [true, false] {
        let mut frame = String::new();
        peer.read_line(&mut frame).await.unwrap();
        let msg = serde_json::from_str(&frame).unwrap();
        if runtime {
            assert!(matches!(
                msg,
                DaemonToGnomeBridge::UpdateRuntimeConfig { .. }
            ));
        } else {
            assert!(matches!(msg, DaemonToGnomeBridge::SetBindings { .. }));
        }
    }
    peer.write_all(b"{\"type\":\"UserDragStarted\",\"window_id\":7}\n")
        .await
        .unwrap();
    assert!(matches!(
        events.recv().await,
        Some(PlatformEvent::UserDragStarted { .. })
    ));
}

async fn assert_retired(events: &mut tokio::sync::mpsc::Receiver<PlatformEvent>, token: u64) {
    assert!(matches!(
        events.recv().await,
        Some(PlatformEvent::BridgeDragCancelled { .. })
    ));
    assert!(matches!(
        events.recv().await,
        Some(PlatformEvent::RpcResult {
            token: aero_platform::CommandToken(id),
            result: Err(aero_platform::PlatformError::BridgeDisconnected), ..
        }) if id == token
    ));
}

async fn exercise_accept_pressure(address: &str) {
    use aero_platform::{CommandToken, RpcPayload};
    use rustix::process::{Resource, getrlimit, setrlimit};
    let connect = || zbus::connection::Builder::address(address).build();
    let shell = connect().await.unwrap();
    let name = "io.aerogrid.test.AcceptPressure";
    shell.request_name(name).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = GnomeBackendConfig::new(
        dir.path().join("state"),
        CompiledKeymap {
            mode: "main".into(),
            bindings: vec![],
        },
    );
    cfg.expected_shell_bus_name = name.into();
    cfg.include_system_lock_bus = false;
    let (sink, mut events) = tokio::sync::mpsc::channel(16);
    let backend = GnomeBackend::start(
        cfg,
        connect().await.unwrap(),
        Arc::new(move |ev| {
            sink.try_send(ev).unwrap();
        }),
    )
    .unwrap();
    let mut live = BufReader::new(UnixStream::connect(backend.socket_path()).await.unwrap());
    start_drag(&mut live, &mut events).await;
    pending_close(&backend, &mut live, 1).await;

    let mut limit = getrlimit(Resource::Nofile);
    limit.current = Some(limit.current.unwrap_or(64).min(64));
    setrlimit(Resource::Nofile, limit).unwrap();
    let (mut rejected, pressure) = queue_under_pressure(&backend);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), live.fill_buf())
            .await
            .is_err(),
        "transient accept failure closed the authenticated client"
    );
    live.write_all(b"{\"type\":\"CloseResult\",\"token\":1,\"closed\":true}\n")
        .await
        .unwrap();
    assert!(matches!(
        events.recv().await,
        Some(PlatformEvent::RpcResult {
            token: CommandToken(1),
            result: Ok(RpcPayload::CloseDispatched { closed: true }),
            ..
        })
    ));
    // A retry must look up the bus owner again, not trust the prior PID.
    shell.release_name(name).await.unwrap();
    drop(pressure);
    assert_eq!(
        tokio::io::AsyncReadExt::read(&mut rejected, &mut [0])
            .await
            .unwrap(),
        0
    );
    pending_close(&backend, &mut live, 2).await;
    shell.request_name(name).await.unwrap();
    let mut next = BufReader::new(UnixStream::connect(backend.socket_path()).await.unwrap());
    assert_retired(&mut events, 2).await;
    start_drag(&mut next, &mut events).await;
    pending_close(&backend, &mut next, 3).await;
    let (_queued, _pressure) = queue_under_pressure(&backend);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), next.fill_buf())
            .await
            .is_err()
    );
    backend.shutdown();
    assert_retired(&mut events, 3).await;
    assert!(events.try_recv().is_err());
}

async fn wait_until<F>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn dbus_session_auto_detection_distinguishes_gnome_and_kde() {
    let bus = PrivateDbus::start().await;
    let probe_conn = bus.connect().await;

    assert_eq!(
        detect_wayland_compositor_on_conn(
            &probe_conn,
            "io.aerogrid.test.GnomeShell",
            "io.aerogrid.test.KWin"
        )
        .await,
        None
    );

    let kde_conn = bus.connect().await;
    kde_conn
        .request_name("io.aerogrid.test.KWin")
        .await
        .expect("claim test KWin name");
    assert_eq!(
        detect_wayland_compositor_on_conn(
            &probe_conn,
            "io.aerogrid.test.GnomeShell",
            "io.aerogrid.test.KWin"
        )
        .await,
        Some(WaylandBackendKind::Kde)
    );

    let gnome_conn = bus.connect().await;
    gnome_conn
        .request_name("io.aerogrid.test.GnomeShell")
        .await
        .expect("claim test GnomeShell name");
    assert_eq!(
        detect_wayland_compositor_on_conn(
            &probe_conn,
            "io.aerogrid.test.GnomeShell",
            "io.aerogrid.test.KWin"
        )
        .await,
        Some(WaylandBackendKind::Gnome)
    );
}

struct MockGnomeRecovery {
    calls: Arc<Mutex<u32>>,
    restored: u32,
}

#[interface(name = "org.aerogrid.GnomeBridge")]
impl MockGnomeRecovery {
    fn fence_and_recover_windows(&self, daemon_pid: u32) -> u32 {
        assert_eq!(daemon_pid, std::process::id());
        self.recover_windows()
    }

    fn recover_windows(&self) -> u32 {
        let mut g = self.calls.lock().unwrap();
        *g += 1;
        self.restored
    }
}

async fn restore_gnome(
    backend: &Arc<GnomeBackend>,
    peer: &mut BufReader<UnixStream>,
    count: usize,
    budget: Duration,
    reply: Option<aero_platform::RestoreSummary>,
) -> aero_platform::RestoreSummary {
    use aero_platform::RecoveryEntry;
    let backend = Arc::clone(backend);
    let entries: Vec<_> = (0..count)
        .map(|id| RecoveryEntry {
            handle: PlatformWindowHandle(u64::try_from(id).unwrap() + 1),
            pid: 42,
            process_start_time: 1,
            restore_rect: Rect::new(0, 0, 800, 600),
            parked_corner_pos: None,
            hide_method: HideMethod::WaylandMinimize,
            taskbar_removed: false,
            parked_size: None,
        })
        .collect();
    let restore =
        tokio::task::spawn_blocking(move || backend.restore_all_windows_blocking(&entries, budget));
    let DaemonToGnomeBridge::RestoreAll { token } = read_command(peer).await else {
        panic!("expected RestoreAll");
    };
    if let Some(summary) = reply {
        let mut bytes = serde_json::to_vec(&GnomeBridgeToDaemon::RestoreSummary {
            token,
            restored: summary.restored,
            failed: summary.failed,
        })
        .unwrap();
        bytes.push(b'\n');
        peer.write_all(&bytes).await.unwrap();
    }
    tokio::time::timeout(budget + Duration::from_secs(1), restore)
        .await
        .unwrap()
        .unwrap()
}

async fn restore_peer(backend: &GnomeBackend, active: bool) -> BufReader<UnixStream> {
    let mut peer = BufReader::new(UnixStream::connect(backend.socket_path()).await.unwrap());
    peer.write_all(b"{\"type\":\"Hello\",\"protocol_version\":1}\n")
        .await
        .unwrap();
    assert!(matches!(
        read_command(&mut peer).await,
        DaemonToGnomeBridge::UpdateRuntimeConfig { wm_active, .. } if wm_active == active
    ));
    if active {
        assert!(matches!(
            read_command(&mut peer).await,
            DaemonToGnomeBridge::SetBindings { .. }
        ));
    }
    peer
}

fn restore_config(tmp: &tempfile::TempDir, bus: &PrivateDbus, name: &str) -> GnomeBackendConfig {
    let mut cfg = GnomeBackendConfig::new(
        tmp.path().join("state"),
        CompiledKeymap {
            mode: "main".into(),
            bindings: vec![],
        },
    );
    cfg.expected_shell_bus_name = name.into();
    cfg.recovery_bus_address = Some(bus.address.parse().unwrap());
    cfg.include_system_lock_bus = false;
    cfg
}

async fn gnome_restore_case(budget: Duration) {
    use aero_platform::RestoreSummary;
    let bus = PrivateDbus::start().await;
    let shell = bus.connect().await;
    let name = "io.aerogrid.test.Restore";
    // Dispatch unknown-object errors now, not after the recovery service
    // is registered for the success cases below.
    let server = shell.object_server();
    shell.request_name(name).await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = restore_config(&tmp, &bus, name);
    let backend = GnomeBackend::start(cfg, bus.connect().await, Arc::new(|_| {})).unwrap();
    let mut peer = restore_peer(&backend, true).await;

    // Authenticated but silent UDS. The shell owns the name without
    // exporting RecoverWindows, so any fallback must fail too.
    for count in [2, 0] {
        let summary = restore_gnome(&backend, &mut peer, count, budget, None).await;
        assert_eq!(
            summary,
            RestoreSummary {
                restored: 0,
                failed: count.max(1)
            }
        );
        assert!(!summary.all_restored());
    }
    let calls = Arc::new(Mutex::new(0));
    server
        .at(
            GNOME_RECOVERY_DBUS_PATH,
            MockGnomeRecovery {
                calls: Arc::clone(&calls),
                restored: 0,
            },
        )
        .await
        .unwrap();
    if budget.is_zero() {
        // Even an available fallback must not run beyond the shared deadline.
        assert_eq!(
            restore_gnome(&backend, &mut peer, 0, budget, None).await,
            RestoreSummary {
                restored: 0,
                failed: 1
            }
        );
        assert_eq!(*calls.lock().unwrap(), 0);
    } else {
        for summary in [
            RestoreSummary::default(),
            RestoreSummary {
                restored: 2,
                failed: 0,
            },
            RestoreSummary {
                restored: 1,
                failed: 1,
            },
        ] {
            assert_eq!(
                restore_gnome(
                    &backend,
                    &mut peer,
                    summary.restored + summary.failed,
                    budget,
                    Some(summary)
                )
                .await,
                summary
            );
        }
        assert_eq!(*calls.lock().unwrap(), 0);
        assert_eq!(
            restore_gnome(&backend, &mut peer, 0, budget, None).await,
            RestoreSummary::default()
        );
        assert_eq!(*calls.lock().unwrap(), 1);
    }
    backend.shutdown();
}

#[tokio::test]
async fn gnome_restore_exhausted_deadline() {
    gnome_restore_case(Duration::ZERO).await;
}

#[tokio::test]
async fn gnome_restore_dbus_fallback() {
    gnome_restore_case(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn gnome_restore_unfenced_count_is_only_for_standalone_recovery() {
    struct Legacy {
        restored: u32,
    }
    #[interface(name = "org.aerogrid.GnomeBridge")]
    impl Legacy {
        fn recover_windows(&self) -> u32 {
            self.restored
        }
    }
    let bus = PrivateDbus::start().await;
    let shell = bus.connect().await;
    let name = "io.aerogrid.test.Legacy";
    shell
        .object_server()
        .at(GNOME_RECOVERY_DBUS_PATH, Legacy { restored: 0 })
        .await
        .unwrap();
    shell.request_name(name).await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let conn = bus.connect().await;
    assert_eq!(recover_gnome_via_dbus(&conn, name).await.unwrap(), 0);
    let backend =
        GnomeBackend::start(restore_config(&tmp, &bus, name), conn, Arc::new(|_| {})).unwrap();
    let mut peer = restore_peer(&backend, true).await;
    let summary = restore_gnome(&backend, &mut peer, 1, Duration::from_secs(1), None).await;
    assert!(!summary.all_restored());
    backend.shutdown();
}

#[tokio::test]
async fn gnome_restore_no_late_connect_after_backlog_clears() {
    let bus = PrivateDbus::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("saturated.sock");
    let socket = tokio::net::UnixSocket::new_stream().unwrap();
    socket.bind(&path).unwrap();
    // Linux permits one queued client with listen(0). A blocking connect
    // from a second client will remain stuck until we accept the first.
    let listener = socket.listen(0).unwrap();
    let _first = UnixStream::connect(&path).await.unwrap();
    let mut cfg = restore_config(&tmp, &bus, "io.aerogrid.test.Saturated");
    cfg.recovery_bus_address = Some(format!("unix:path={}", path.display()).parse().unwrap());
    let backend = GnomeBackend::start(cfg, bus.connect().await, Arc::new(|_| {})).unwrap();
    let result = tokio::task::spawn_blocking(move || {
        backend.restore_all_windows_blocking(&[], Duration::from_millis(400))
    })
    .await
    .unwrap();
    assert!(!result.all_restored());
    let _accepted = listener.accept().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(500), listener.accept())
            .await
            .is_err(),
        "blocking recovery connect survived the deadline and backend shutdown"
    );
}

#[tokio::test]
async fn gnome_restore_rejects_a_different_session_bus() {
    let original = PrivateDbus::start().await;
    let replacement = PrivateDbus::start().await;
    let shell = replacement.connect().await;
    let calls = Arc::new(Mutex::new(0));
    shell
        .object_server()
        .at(
            GNOME_RECOVERY_DBUS_PATH,
            MockGnomeRecovery {
                calls: Arc::clone(&calls),
                restored: 3,
            },
        )
        .await
        .unwrap();
    shell.request_name("org.gnome.Shell").await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = restore_config(&tmp, &replacement, "org.gnome.Shell");
    let backend = GnomeBackend::start(cfg, original.connect().await, Arc::new(|_| {})).unwrap();
    let result = tokio::task::spawn_blocking(move || {
        backend.restore_all_windows_blocking(&[], Duration::from_secs(2))
    })
    .await
    .unwrap();
    assert_eq!(
        result,
        aero_platform::RestoreSummary {
            restored: 0,
            failed: 1
        }
    );
    assert_eq!(*calls.lock().unwrap(), 0);
}

// Read the method call directly so we can hold replies without spawning
// server-side tasks on the runtime whose client lifetime we measure.
async fn held_recovery(stream: &mut zbus::MessageStream) -> zbus::Message {
    use futures_lite::StreamExt;
    loop {
        let msg = stream.next().await.unwrap().unwrap();
        let header = msg.header();
        if header.message_type() == zbus::message::Type::MethodCall {
            assert_eq!(header.path().unwrap().as_str(), GNOME_RECOVERY_DBUS_PATH);
            assert_eq!(header.member().unwrap().as_str(), "FenceAndRecoverWindows");
            return msg;
        }
    }
}

async fn wait_for_client_exit(shell: &zbus::Connection, call: &zbus::Message) {
    let dbus = zbus::fdo::DBusProxy::new(shell).await.unwrap();
    let sender = call.header().sender().unwrap().to_owned();
    tokio::time::timeout(Duration::from_secs(2), async {
        while dbus.name_has_owner(sender.clone().into()).await.unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recovery client retained its D-Bus connection");
}

#[tokio::test]
async fn gnome_restore_bounds_pending_clients() {
    use aero_platform::RestoreSummary;
    use tokio::time::timeout;

    let bus = PrivateDbus::start().await;
    let shell = bus.connect().await;
    let name = "io.aerogrid.test.HeldRecovery";
    shell.request_name(name).await.unwrap();
    let mut stream = zbus::MessageStream::from(&shell);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = restore_config(&tmp, &bus, name);
    let client = bus.connect().await;
    let backend = GnomeBackend::start(cfg, client.clone(), Arc::new(|_| {})).unwrap();
    // Disconnected UDS: the full budget belongs to the D-Bus fallback.
    let start = |budget| {
        let backend = Arc::clone(&backend);
        tokio::task::spawn_blocking(move || backend.restore_all_windows_blocking(&[], budget))
    };
    let bound = Duration::from_secs(2);
    let failure = RestoreSummary {
        restored: 0,
        failed: 1,
    };
    let warmup = start(bound);
    let call = timeout(bound, held_recovery(&mut stream)).await.unwrap();
    shell.reply(&call.header(), &0u32).await.unwrap();
    assert_eq!(warmup.await.unwrap(), RestoreSummary::default());
    wait_for_client_exit(&shell, &call).await;

    let metrics = tokio::runtime::Handle::current().metrics();
    let baseline = metrics.num_alive_tasks();
    let mut pending = Vec::new();
    for _ in 0..2 {
        let restore = start(Duration::from_millis(400));
        let call = timeout(bound, held_recovery(&mut stream)).await.unwrap();
        assert_eq!(timeout(bound, restore).await.unwrap().unwrap(), failure);
        wait_for_client_exit(&shell, &call).await;
        pending.push(call);
    }
    timeout(bound, async {
        while metrics.num_alive_tasks() > baseline {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed-out RecoverWindows tasks still alive with replies held");

    let next = start(bound);
    let current = timeout(bound, held_recovery(&mut stream)).await.unwrap();
    for late in pending {
        shell.reply(&late.header(), &99u32).await.unwrap();
    }
    shell.reply(&current.header(), &3u32).await.unwrap();
    assert_eq!(
        next.await.unwrap(),
        RestoreSummary {
            restored: 3,
            failed: 0
        }
    );

    // A silent UDS uses half of the same second, not an extra half-second.
    // A reconnect after terminal restoration must not re-arm hotkeys.
    // restore_gnome requires RestoreAll to be the next command.
    let mut peer = restore_peer(&backend, false).await;
    let (result, late) = timeout(Duration::from_millis(1300), async {
        tokio::join!(
            restore_gnome(&backend, &mut peer, 2, Duration::from_secs(1), None),
            held_recovery(&mut stream)
        )
    })
    .await
    .expect("fallback exceeded shared restore budget");
    assert_eq!(
        result,
        RestoreSummary {
            restored: 0,
            failed: 2
        }
    );
    wait_for_client_exit(&shell, &late).await;
    shell.reply(&late.header(), &99u32).await.unwrap();
    drop(peer);

    let interrupted = start(Duration::from_secs(5));
    let held = timeout(Duration::from_secs(4), held_recovery(&mut stream))
        .await
        .unwrap();
    backend.shutdown();
    assert_eq!(timeout(bound, interrupted).await.unwrap().unwrap(), failure);
    wait_for_client_exit(&shell, &held).await;
    assert_eq!(start(bound).await.unwrap(), failure);
    drop(backend);
    timeout(bound, client.graceful_shutdown()).await.unwrap();
    shell.reply(&held.header(), &99u32).await.unwrap();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn gnome_bridge_uds_pid_auth_reconnect_dispatch_and_dbus_recovery() {
    let bus = PrivateDbus::start().await;
    let shell_bus_name = "io.aerogrid.test.MockGnomeShell";
    let shell_conn = bus.connect().await;
    let recover_calls = Arc::new(Mutex::new(0u32));
    shell_conn
        .object_server()
        .at(
            GNOME_RECOVERY_DBUS_PATH,
            MockGnomeRecovery {
                calls: Arc::clone(&recover_calls),
                restored: 3,
            },
        )
        .await
        .expect("export mock GnomeBridge recovery");
    shell_conn
        .request_name(shell_bus_name)
        .await
        .expect("claim mock GnomeShell name");

    let daemon_conn = bus.connect().await;
    let events: Arc<Mutex<Vec<PlatformEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_clone = Arc::clone(&events);
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");

    let mut cfg = GnomeBackendConfig::new(
        state_dir,
        CompiledKeymap {
            mode: "main".to_owned(),
            bindings: vec![CompiledBinding {
                id: 1,
                raw_notation: "alt-h".to_owned(),
                modifiers: KeyModifiers::ALT,
                logical_key: LogicalKey("h".to_owned()),
                ansi_physical_key: PhysicalKey::H,
                repeatable: true,
            }],
        },
    );
    cfg.expected_shell_bus_name = shell_bus_name.to_owned();
    cfg.recovery_bus_address = Some(bus.address.parse().unwrap());
    cfg.include_system_lock_bus = false;

    let backend = GnomeBackend::start(
        cfg,
        daemon_conn.clone(),
        Arc::new(move |ev| {
            ev_clone.lock().unwrap().push(ev);
        }),
    )
    .expect("start GnomeBackend");

    // Verify socket permissions are strictly 0600 (`R2-C2`).
    let sock_mode = std::fs::metadata(backend.socket_path())
        .expect("stat aerogrid-gnome.sock")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sock_mode, 0o600, "aerogrid-gnome.sock MUST be 0600");

    // Connect as the same PID that owns `shell_bus_name`.
    let stream = UnixStream::connect(backend.socket_path())
        .await
        .expect("connect to aerogrid-gnome.sock");
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let point = aero_platform::Point::new(137, 9);
    assert!(!backend.query_gnome_pointer(1, aero_platform::CommandToken(137)));
    assert!(!backend.dispatch_gnome_warp(1, 1, point, &|| panic!("not ready")));
    let hello = GnomeBridgeToDaemon::Hello {
        protocol_version: 1,
        gnome_shell_version: "50.0".to_owned(),
        monitors: vec![sample_monitor()],
        is_reconnect: true,
        windows: vec![
            GnomeWindowWire {
                window_id: 101,
                pid: 2001,
                wm_class: "Alacritty".to_owned(),
                wm_class_instance: "Alacritty".to_owned(),
                gtk_application_id: None,
                sandboxed_app_id: None,
                title: "shell".to_owned(),
                window_type: "normal".to_owned(),
                is_transient: false,
                is_attached_dialog: false,
                is_skip_taskbar: false,
                is_override_redirect: false,
                allows_move: true,
                allows_resize: true,
                is_fullscreen: false,
                is_minimized: true,
                hidden_by_aerogrid: Some(true),
                is_xwayland: false,
                wm_role: None,
                is_above: false,
                min_width: None,
                min_height: None,
                max_width: None,
                max_height: None,
                frame: Rect::new(0, 32, 960, 1048),
            },
            GnomeWindowWire {
                window_id: 102,
                pid: 2002,
                wm_class: "Steam".to_owned(),
                wm_class_instance: "steam".to_owned(),
                gtk_application_id: None,
                sandboxed_app_id: None,
                title: "Steam".to_owned(),
                window_type: "normal".to_owned(),
                is_transient: false,
                is_attached_dialog: false,
                is_skip_taskbar: false,
                is_override_redirect: false,
                allows_move: true,
                allows_resize: true,
                is_fullscreen: false,
                is_minimized: true,
                hidden_by_aerogrid: Some(false),
                is_xwayland: true,
                wm_role: None,
                is_above: false,
                min_width: None,
                min_height: None,
                max_width: None,
                max_height: None,
                frame: Rect::new(960, 32, 960, 1048),
            },
        ],
    };
    let mut hello_line = serde_json::to_vec(&hello).expect("encode hello");
    hello_line.push(b'\n');
    write_half
        .write_all(&hello_line)
        .await
        .expect("write hello");

    // Backend MUST emit `BridgeReconnected` with both windows & `is_xwayland` preserved (`R2-C1`).
    wait_until(Duration::from_secs(2), || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, PlatformEvent::BridgeReconnected { .. }))
    })
    .await;
    {
        let evs = events.lock().unwrap();
        let recon = evs
            .iter()
            .find_map(|e| match e {
                PlatformEvent::BridgeReconnected {
                    gnome: Some(snapshot),
                    monitors,
                    live_windows,
                    minimize_ownership_known: true,
                    ..
                } => Some((monitors, live_windows, snapshot)),
                _ => None,
            })
            .expect("BridgeReconnected");
        assert_eq!(recon.0.len(), 1);
        assert_eq!(recon.1.len(), 2);
        assert!(!recon.1[0].is_xwayland);
        assert!(recon.1[1].is_xwayland);
        assert!(!recon.1[0].is_minimized);
        assert!(recon.1[1].is_minimized);
        assert_eq!(recon.2.owned, [PlatformWindowHandle(101)].into());
        assert!(recon.2.ambiguous.is_empty());
        assert_eq!(recon.2.epoch, 1);
    }

    // Drain replayed `UpdateRuntimeConfig` + `SetBindings` frames from daemon -> bridge.
    let mut replayed = Vec::new();
    for _ in 0..2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .expect("read replay timeout")
            .expect("read replay");
        let parsed: DaemonToGnomeBridge = serde_json::from_str(&line).expect("parse replay");
        replayed.push(parsed);
    }
    assert!(matches!(
        replayed[0],
        DaemonToGnomeBridge::UpdateRuntimeConfig { .. }
    ));
    assert!(matches!(
        replayed[1],
        DaemonToGnomeBridge::SetBindings { .. }
    ));

    assert!(!backend.dispatch_gnome_warp(2, 2, point, &|| panic!("wrong epoch")));
    assert!(!backend.dispatch_gnome_warp(1, 2, aero_platform::Point::new(9, 9), &|| false));
    assert!(backend.dispatch_gnome_warp(1, 3, point, &|| true));
    let mut warp = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut warp))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<DaemonToGnomeBridge>(&warp).unwrap(),
        DaemonToGnomeBridge::WarpPointer { point }
    );

    // Dispatch `ShowAndMove` with `is_native_fullscreen: true` and `HideAndFocus`.
    backend.dispatch_show_and_move(
        1,
        vec![WindowShowMoveOp {
            handle: PlatformWindowHandle(101),
            tx_gen: 9,
            topology_epoch: 1,
            unhide: true,
            target_rect: Rect::new(0, 0, 1920, 1080),
            is_floating: false,
            is_native_fullscreen: true,
            cross_dpi_move: false,
        }],
    );
    let mut show_line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut show_line))
        .await
        .expect("read ShowAndMove timeout")
        .expect("read ShowAndMove");
    let show_msg: DaemonToGnomeBridge =
        serde_json::from_str(&show_line).expect("parse ShowAndMove");
    match show_msg {
        DaemonToGnomeBridge::ShowAndMove { ops } => {
            assert_eq!(ops.len(), 1);
            assert!(ops[0].is_native_fullscreen);
            assert!(ops[0].unhide);
        }
        other => panic!("expected ShowAndMove, got {other:?}"),
    }

    // Real bridge frames from both older and Alt-aware GNOME extensions.
    write_half.write_all(concat!(
        "{\"type\":\"UserDragStarted\",\"window_id\":101}\n",
        "{\"type\":\"UserDragStarted\",\"window_id\":102,\"alt_move_start\":{\"x\":960,\"y\":32,\"width\":960,\"height\":1048}}\n",
        "{\"type\":\"UserDragEnded\",\"window_id\":102,\"final_rect\":{\"x\":960,\"y\":32,\"width\":960,\"height\":1048}}\n"
    ).as_bytes()).await.unwrap();
    wait_until(Duration::from_secs(2), || {
        let events = events.lock().unwrap();
        events
            .iter()
            .any(|e| matches!(e, PlatformEvent::UserDragEnded { .. }))
            && events.iter().any(|e| {
                matches!(
                    e,
                    PlatformEvent::UserDragStarted {
                        handle: PlatformWindowHandle(101),
                        alt_move_start: None,
                        ..
                    }
                )
            })
            && events.iter().any(|e| {
                matches!(e, PlatformEvent::UserDragStarted {
            handle: PlatformWindowHandle(102), alt_move_start: Some(frame), ..
        } if *frame == Rect::new(960,32,960,1048))
            })
    })
    .await;

    let before = events.lock().unwrap().len();
    write_half.write_all(concat!(
        "{\"type\":\"UserDragStarted\",\"window_id\":101,\"gesture_id\":1}\n",
        "{\"type\":\"UserDragStarted\",\"window_id\":101,\"gesture_id\":2,\"alt_move_start\":{\"x\":0,\"y\":32,\"width\":960,\"height\":1048}}\n",
        "{\"type\":\"UserDragStarted\",\"window_id\":101,\"gesture_id\":2}\n",
        "{\"type\":\"UserDragEnded\",\"window_id\":101,\"gesture_id\":1,\"final_rect\":{\"x\":1,\"y\":32,\"width\":960,\"height\":1048}}\n",
        "{\"type\":\"UserDragEnded\",\"window_id\":101,\"gesture_id\":2,\"final_rect\":{\"x\":77,\"y\":32,\"width\":960,\"height\":1048}}\n",
        "{\"type\":\"UserDragStarted\",\"window_id\":101,\"gesture_id\":1}\n"
    ).as_bytes()).await.unwrap();

    // Send `FrameApplied` back and assert `ApplyOutcome::Applied`.
    let mut ack = serde_json::to_vec(&GnomeBridgeToDaemon::FrameApplied {
        window_id: 101,
        tx_gen: 9,
        observed_rect: Rect::new(0, 0, 1920, 1080),
    })
    .unwrap();
    ack.push(b'\n');
    write_half.write_all(&ack).await.unwrap();
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::Applied { tx_gen: 9, .. },
                    ..
                }
            )
        })
    })
    .await;

    assert_gesture_order(&events.lock().unwrap()[before..], true, false);
    // #107: the bridge has read the hide, but its acknowledgement is still in flight
    // when a newer show arms the async configure tracker.
    let start = events.lock().unwrap().len();
    backend.dispatch_hide_and_focus(
        2,
        vec![WindowHideOp {
            handle: PlatformWindowHandle(102),
            tx_gen: 11,
            topology_epoch: 1,
            method: HideMethod::WaylandMinimize,
            corner_attempt: None,
            resize_park: None,
            park_position: None,
            restore_rect: Rect::new(0, 0, 400, 400),
        }],
        None,
    );
    let mut hide_line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut hide_line))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        serde_json::from_str(&hide_line).unwrap(),
        DaemonToGnomeBridge::HideAndFocus { hides, .. }
            if hides.len() == 1 && hides[0].window_id == 102 && hides[0].tx_gen == 11
    ));
    backend.dispatch_show_and_move(
        3,
        vec![WindowShowMoveOp {
            handle: PlatformWindowHandle(102),
            tx_gen: 12,
            topology_epoch: 1,
            unhide: true,
            target_rect: Rect::new(960, 32, 960, 1048),
            is_floating: false,
            is_native_fullscreen: false,
            cross_dpi_move: false,
        }],
    );
    let mut second_show_line = String::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        reader.read_line(&mut second_show_line),
    )
    .await
    .expect("read ShowAndMove 2")
    .expect("read ShowAndMove 2");
    assert!(matches!(
        serde_json::from_str(&second_show_line).unwrap(),
        DaemonToGnomeBridge::ShowAndMove { ops }
            if ops.len() == 1 && ops[0].window_id == 102 && ops[0].tx_gen == 12 && ops[0].unhide
    ));
    let target = Rect::new(960, 32, 960, 1048);
    let mut replies = Vec::new();
    for reply in [
        GnomeBridgeToDaemon::WindowHidden {
            window_id: 102,
            tx_gen: 11,
        },
        GnomeBridgeToDaemon::FrameApplied {
            window_id: 102,
            tx_gen: 12,
            observed_rect: Rect::new(0, 0, 400, 400),
        },
        GnomeBridgeToDaemon::WindowGeometryObserved {
            window_id: 102,
            rect: target,
            left_mouse_down: false,
        },
    ] {
        serde_json::to_writer(&mut replies, &reply).unwrap();
        replies.push(b'\n');
    }
    write_half.write_all(&replies).await.unwrap();
    // Geometry is forwarded after settlement, so it fences both earlier replies.
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap()[start..].iter().any(|e| matches!(
            e,
            PlatformEvent::WindowGeometryObserved { handle: PlatformWindowHandle(102), rect, .. }
                if *rect == target
        ))
    })
    .await;
    let outcomes: Vec<_> = events.lock().unwrap()[start..]
        .iter()
        .filter_map(|e| match e {
            PlatformEvent::ApplyOutcome { outcome, .. } => Some(outcome.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            ApplyOutcome::Hidden {
                handle: PlatformWindowHandle(102),
                tx_gen: 11,
            },
            ApplyOutcome::Applied {
                handle: PlatformWindowHandle(102),
                tx_gen: 12,
                observed_rect: target,
            },
        ]
    );

    // Overflow recovery (#86): the same authenticated stream publishes the
    // surviving window and changed strut without replaying reconnect commands.
    let mut refresh = hello;
    let work_area = Rect::new(0, 48, 1920, 1032);
    if let GnomeBridgeToDaemon::Hello {
        monitors,
        windows,
        is_reconnect,
        ..
    } = &mut refresh
    {
        *is_reconnect = false;
        windows.truncate(1);
        windows[0].hidden_by_aerogrid = Some(false);
        monitors[0].work_area = work_area;
    }
    let mut line = serde_json::to_vec(&refresh).unwrap();
    line.push(b'\n');
    write_half.write_all(&line).await.unwrap();
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap().iter().any(|event| {
            matches!(event, PlatformEvent::BridgeReconnected { gnome: Some(snapshot), monitors, live_windows, .. }
                if snapshot.epoch == 1 && snapshot.owned.is_empty()
                && monitors.len() == 1 && monitors[0].work_area == work_area
                && live_windows.len() == 1 && live_windows[0].is_minimized
                && live_windows[0].handle == PlatformWindowHandle(101))
        })
    })
    .await;
    backend.request_full_refresh(86);
    let mut next_command = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut next_command))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonToGnomeBridge>(&next_command).unwrap(),
        DaemonToGnomeBridge::RequestFullRefresh { epoch: 86 }
    ));

    // Negative cross-PID auth test (`R1-H8`): spawn a real subprocess (distinct PID != shell PID)
    // trying to connect to `aerogrid-gnome.sock`; daemon MUST reject & close before accepting Hello!
    let sock_for_child = backend.socket_path().to_string_lossy().into_owned();
    let probe = tokio::task::spawn_blocking(move || {
        Command::new("python3")
            .args([
                "-c",
                r#"
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2.0)
s.connect(sys.argv[1])
try:
    s.sendall(b'{"type":"Hello","protocol_version":1,"monitors":[],"windows":[]}\n')
    data = s.recv(1024)
    # Unauthorized peer MUST get immediate EOF (b"") with zero daemon replay frames!
    sys.exit(0 if data == b"" else 1)
except (BrokenPipeError, ConnectionResetError):
    sys.exit(0)
"#,
                &sock_for_child,
            ])
            .status()
            .expect("spawn python3 cross-PID auth probe")
    })
    .await
    .expect("join python3 probe task");
    assert!(
        probe.success(),
        "unauthorized different-PID peer MUST be rejected on aerogrid-gnome.sock (`R1-H8`)"
    );

    // Replace an active reader, reuse ID 1 and close the old socket late.
    let before = events.lock().unwrap().len();
    write_half
        .write_all(b"{\"type\":\"UserDragStarted\",\"window_id\":101,\"gesture_id\":3}\n")
        .await
        .unwrap();
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap()[before..]
            .iter()
            .any(|ev| matches!(ev, PlatformEvent::UserDragStarted { .. }))
    })
    .await;
    // Leave a real UDS restore outstanding. Replacement must release its waiter
    // to D-Bus well before the ten-second UDS budget expires (#143).
    let restoring = Arc::clone(&backend);
    let waiter = tokio::task::spawn_blocking(move || {
        restoring.restore_all_windows_blocking(&[], Duration::from_secs(20))
    });
    assert!(matches!(
        read_command(&mut reader).await,
        DaemonToGnomeBridge::RestoreAll { .. }
    ));
    let mut next = UnixStream::connect(backend.socket_path()).await.unwrap();
    let summary = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("replacement did not release pending restore")
        .unwrap();
    assert_eq!((summary.restored, summary.failed), (3, 0));
    assert_eq!(*recover_calls.lock().unwrap(), 1);
    next.write_all(&hello_line).await.unwrap();
    next.write_all(b"{\"type\":\"UserDragStarted\",\"window_id\":101,\"gesture_id\":1}\n")
        .await
        .unwrap();
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap()[before..]
            .iter()
            .filter(|ev| matches!(ev, PlatformEvent::UserDragStarted { .. }))
            .count()
            == 2
    })
    .await;
    drop(write_half);
    drop(reader);
    next.write_all(b"{\"type\":\"UserDragEnded\",\"window_id\":101,\"gesture_id\":1,\"final_rect\":{\"x\":77,\"y\":0,\"width\":10,\"height\":10}}\n").await.unwrap();
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap()[before..]
            .iter()
            .any(|ev| matches!(ev, PlatformEvent::UserDragEnded { .. }))
    })
    .await;
    assert_gesture_order(&events.lock().unwrap()[before..], false, false);
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap().iter().any(|event| {
            matches!(event,
            PlatformEvent::BridgeReconnected { gnome: Some(snapshot), .. } if snapshot.epoch == 2)
        })
    })
    .await;
    // Closing the socket MUST NOT emit `WindowDestroyed` (`R2-C1`)!
    let before_eof = events.lock().unwrap().len();
    drop(next);
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap()[before_eof..]
            .iter()
            .any(|event| matches!(event, PlatformEvent::BridgeDragCancelled { .. }))
    })
    .await;
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, PlatformEvent::WindowDestroyed { .. })),
        "GNOME bridge EOF MUST NEVER emit WindowDestroyed"
    );

    // Disable while disconnected. The new authenticated stream must receive
    // inactive config and accept only its own restoration generation (#118).
    backend.on_runtime_config_changed(aero_platform::RuntimeBackendConfig::default());
    let mut replacement = BufReader::new(UnixStream::connect(backend.socket_path()).await.unwrap());
    let restore = || {
        vec![WindowShowMoveOp {
            handle: PlatformWindowHandle(101),
            tx_gen: 118,
            topology_epoch: 3,
            unhide: true,
            target_rect: Rect::new(0, 32, 960, 1048),
            is_floating: false,
            is_native_fullscreen: false,
            cross_dpi_move: false,
        }]
    };
    // connect() alone does not prove authentication. A title query either
    // fails synchronously or is admitted to the installed sender. Observe
    // its bytes on this exact socket before sending any Hello.
    let mut token = 143;
    wait_until(Duration::from_secs(2), || {
        token += 1;
        backend.fetch_window_titles_async(aero_platform::CommandToken(token), vec![]);
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| matches!(ev, PlatformEvent::RpcResult { token: t, .. } if t.0 == token))
    })
    .await;
    assert!(matches!(
        read_command(&mut replacement).await,
        DaemonToGnomeBridge::FetchTitles { token: id, .. } if id == token
    ));
    // The sender is installed but Hello is still outstanding. Startup updates
    // must coalesce behind the first runtime config, never overtake replay.
    let startup = TrayMenuState {
        active_workspace: "startup".into(),
        ..TrayMenuState::default()
    };
    backend.update_tray_state(startup.clone());
    backend.on_runtime_config_changed(aero_platform::RuntimeBackendConfig::default());
    let hide = || {
        vec![WindowHideOp {
            handle: PlatformWindowHandle(102),
            tx_gen: 119,
            topology_epoch: 3,
            method: HideMethod::WaylandMinimize,
            corner_attempt: None,
            resize_park: None,
            park_position: None,
            restore_rect: Rect::new(960, 32, 960, 1048),
        }]
    };
    let admissions = std::cell::Cell::new(0);
    let admit = || {
        admissions.set(admissions.get() + 1);
        true
    };
    assert!(!backend.dispatch_gnome_show(3, 118, restore(), true, &admit));
    assert!(!backend.dispatch_gnome_hide(3, 119, hide(), None, &admit));
    assert_eq!(admissions.get(), 0);
    replacement.get_mut().write_all(&hello_line).await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), replacement.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonToGnomeBridge>(&line).unwrap(),
        DaemonToGnomeBridge::UpdateRuntimeConfig {
            wm_active: false,
            ..
        }
    ));
    assert!(matches!(
        read_command(&mut replacement).await,
        DaemonToGnomeBridge::UpdateTrayState { state } if *state == startup
    ));
    // Terminal RestoreAll retired the active keymap. The next frame must be
    // our explicit query, never a replay that grabs shortcuts after shutdown.
    backend.query_pointer_position_async(aero_platform::CommandToken(140));
    assert_eq!(
        read_command(&mut replacement).await,
        DaemonToGnomeBridge::QueryPointer { token: 140 }
    );
    assert!(!backend.dispatch_gnome_show(1, 118, restore(), true, &|| true));
    assert!(!backend.dispatch_gnome_hide(1, 118, vec![], None, &|| true));
    assert!(!backend.dispatch_gnome_show(2, 118, restore(), true, &|| true));
    assert!(!backend.dispatch_gnome_warp(1, 137, point, &|| panic!("old stream")));
    assert!(!backend.query_gnome_pointer(1, aero_platform::CommandToken(137)));
    assert!(backend.query_gnome_pointer(3, aero_platform::CommandToken(138)));
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), replacement.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<DaemonToGnomeBridge>(&line).unwrap(),
        DaemonToGnomeBridge::QueryPointer { token: 138 }
    );
    // Lane 2 serializes lazy moves. A newer query means the previous RPC expired.
    assert!(backend.query_gnome_pointer(3, aero_platform::CommandToken(139)));
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), replacement.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<DaemonToGnomeBridge>(&line).unwrap(),
        DaemonToGnomeBridge::QueryPointer { token: 139 }
    );
    for token in [138, 140, 139] {
        replacement.get_mut().write_all(format!("{{\"type\":\"PointerPosition\",\"token\":{token},\"point\":{{\"x\":4,\"y\":5}}}}\n").as_bytes()).await.unwrap();
    }
    let answered = |id| {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| matches!(ev, PlatformEvent::RpcResult {token, ..} if token.0 == id))
    };
    wait_until(Duration::from_secs(2), || answered(139)).await;
    assert!(answered(140));
    assert!(!answered(138));
    assert!(!backend.dispatch_gnome_hide(2, 118, vec![], None, &|| true));
    assert!(!backend.dispatch_gnome_show(3, 118, restore(), true, &|| false));
    assert!(backend.dispatch_gnome_show(3, 118, restore(), true, &admit));
    assert!(backend.dispatch_gnome_hide(3, 119, hide(), None, &admit));
    assert_eq!(admissions.get(), 2);
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), replacement.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(serde_json::from_str::<DaemonToGnomeBridge>(&line).unwrap(),
        DaemonToGnomeBridge::ShowAndMove { ops } if ops.len() == 1 && ops[0].window_id == 101 && ops[0].unhide && ops[0].tx_gen == 118)
    );
    assert!(matches!(
        read_command(&mut replacement).await,
        DaemonToGnomeBridge::HideAndFocus { hides, .. }
            if hides.len() == 1 && hides[0].window_id == 102 && hides[0].tx_gen == 119
    ));
    replacement.get_mut().write_all(b"{\"type\":\"FrameApplied\",\"window_id\":101,\"tx_gen\":118,\"observed_rect\":{\"x\":0,\"y\":32,\"width\":960,\"height\":1048}}\n").await.unwrap();
    wait_until(Duration::from_secs(2), || {
        events.lock().unwrap().iter().any(|ev| {
            matches!(
                ev,
                PlatformEvent::GnomeFrameApplied {
                    epoch: 3,
                    handle: PlatformWindowHandle(101),
                    tx_gen: 118,
                    ..
                }
            )
        })
    })
    .await;

    // Direct D-Bus `recover_gnome_via_dbus` invokes `/org/aerogrid/GnomeBridge.RecoverWindows()`.
    let restored = recover_gnome_via_dbus(&daemon_conn, shell_bus_name)
        .await
        .expect("recover_gnome_via_dbus");
    assert_eq!(restored, 3);
    assert_eq!(*recover_calls.lock().unwrap(), 2);

    backend.shutdown();
}

async fn read_command(reader: &mut (impl tokio::io::AsyncBufRead + Unpin)) -> DaemonToGnomeBridge {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .expect("command timeout")
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn gnome_replay_precedes_synchronous_updates_under_pressure() {
    use aero_platform::{CommandToken, PlatformError, RpcPayload};
    use std::sync::{OnceLock, Weak};

    let bus = PrivateDbus::start().await;
    let shell = bus.connect().await;
    let name = "io.aerogrid.test.Replay";
    shell.request_name(name).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let map = |mode: &str| CompiledKeymap {
        mode: mode.into(),
        bindings: vec![],
    };
    let tray = |workspace: &str| TrayMenuState {
        workspaces: vec![workspace.into()],
        workspace_window_counts: vec![2],
        active_workspace: workspace.into(),
        ..TrayMenuState::default()
    };
    let mut cfg = GnomeBackendConfig::new(dir.path().join("state"), map("main"));
    cfg.expected_shell_bus_name = name.into();
    cfg.include_system_lock_bus = false;
    let owner = Arc::new(OnceLock::<Weak<GnomeBackend>>::new());
    let weak = Arc::clone(&owner);
    let (sink, mut events) = tokio::sync::mpsc::channel(16);
    let backend = GnomeBackend::start(
        cfg,
        bus.connect().await,
        Arc::new(move |ev| {
            if matches!(&ev, PlatformEvent::BridgeReconnected { gnome: Some(s), .. } if s.epoch == 1)
            {
                let backend = weak.get().unwrap().upgrade().unwrap();
                backend.update_tray_state(tray("new"));
                backend.set_active_bindings_async(CommandToken(41), "live", Arc::new(map("live")));
            }
            let _ = sink.try_send(ev);
        }),
    )
    .unwrap();
    owner.set(Arc::downgrade(&backend)).unwrap();
    backend.update_tray_state(tray("old"));
    let hello = b"{\"type\":\"Hello\",\"protocol_version\":1}\n";
    let mut peer = BufReader::new(UnixStream::connect(backend.socket_path()).await.unwrap());
    peer.write_all(hello).await.unwrap();
    assert!(matches!(
        read_command(&mut peer).await,
        DaemonToGnomeBridge::UpdateRuntimeConfig { .. }
    ));
    let mut wire = Vec::new();
    for _ in 0..2 {
        let DaemonToGnomeBridge::UpdateTrayState { state } = read_command(&mut peer).await else {
            panic!("expected tray state");
        };
        let DaemonToGnomeBridge::SetBindings { token, mode, .. } = read_command(&mut peer).await
        else {
            panic!("expected bindings");
        };
        assert_eq!(state.workspace_window_counts, [2]);
        wire.push((state.active_workspace, token, mode));
    }
    assert_eq!(
        wire,
        [
            ("old".into(), 0, "main".into()),
            ("new".into(), 41, "live".into())
        ]
    );
    // No yield on this current-thread runtime: fill exactly the bounded
    // queue while token 41 is still awaiting the bridge's reply.
    for epoch in 0..256 {
        backend.request_full_refresh(epoch);
    }
    backend.set_active_bindings_async(CommandToken(42), "latest", Arc::new(map("latest")));
    for i in 0..256 {
        assert!(
            matches!(read_command(&mut peer).await, DaemonToGnomeBridge::RequestFullRefresh { epoch } if epoch == i)
        );
    }
    peer.write_all(b"{\"type\":\"BindingsResult\",\"token\":41,\"mode\":\"live\",\"ok\":true}\n")
        .await
        .unwrap();
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
    };
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    assert!(matches!(
        next().await,
        PlatformEvent::RpcResult {
            token: CommandToken(42),
            result: Err(PlatformError::BridgeDisconnected),
            ..
        }
    ));
    assert!(
        matches!(next().await, PlatformEvent::RpcResult { token: CommandToken(41), result: Ok(RpcPayload::BindingsApplied { mode, .. }), .. } if mode == "live")
    );

    let mut replacement = BufReader::new(UnixStream::connect(backend.socket_path()).await.unwrap());
    replacement.write_all(hello).await.unwrap();
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeDragCancelled { .. }
    ));
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    assert!(matches!(
        read_command(&mut replacement).await,
        DaemonToGnomeBridge::UpdateRuntimeConfig { .. }
    ));
    assert!(
        matches!(read_command(&mut replacement).await, DaemonToGnomeBridge::UpdateTrayState { state } if *state == tray("new"))
    );
    assert!(
        matches!(read_command(&mut replacement).await, DaemonToGnomeBridge::SetBindings { token: 0, mode, .. } if mode == "latest")
    );
    replacement
        .write_all(b"{\"type\":\"Hello\",\"protocol_version\":1,\"is_reconnect\":false}\n")
        .await
        .unwrap();
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    backend.request_full_refresh(999);
    assert!(matches!(
        read_command(&mut replacement).await,
        DaemonToGnomeBridge::RequestFullRefresh { epoch: 999 }
    ));
    // Use the real stream and ReloadConfig as a barrier for denied requests.
    for (enabled, read_only, allowed) in [
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let mut state = tray("E");
        state.enabled = enabled;
        state.read_only = read_only;
        state.config_editor = true;
        state.workspace_window_ids = vec![vec![5, 6]];
        state.workspace_window_tokens = vec![vec![0, 93]];
        state.workspace_labels.insert("E".into(), "Editors".into());
        backend.update_tray_state(state.clone());
        assert!(
            matches!(read_command(&mut replacement).await, DaemonToGnomeBridge::UpdateTrayState {state: received} if *received == state)
        );
        for (action, workspace, token) in [
            ("EditConfig", Some("E"), None),
            ("EditConfig", None, Some(93)),
            ("OpenAppRules", Some("E"), None),
            ("OpenAppRules", None, Some(93)),
            ("AppSettings", Some("E"), Some(93)),
            ("AppSettings", None, None),
            ("AppSettings", None, Some(0)),
            ("AppSettings", None, Some(6)),
            ("EditConfig", None, None),
            ("OpenAppRules", None, None),
            ("OpenInEditor", None, None),
            ("AppSettings", None, Some(93)),
            ("ReloadConfig", None, None),
        ] {
            let frame = serde_json::json!({"type":"TrayAction","action":action,"workspace":workspace,"token":token});
            replacement
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
        if !read_only {
            assert!(matches!(
                next().await,
                PlatformEvent::TrayAction {
                    action: TrayAction::EditConfig,
                    ..
                }
            ));
            assert!(matches!(
                next().await,
                PlatformEvent::TrayAction {
                    action: TrayAction::OpenAppRules,
                    ..
                }
            ));
        }
        if allowed {
            assert!(matches!(
                next().await,
                PlatformEvent::TrayAction {
                    action: TrayAction::AppSettings(93),
                    ..
                }
            ));
        }
        assert!(matches!(
            next().await,
            PlatformEvent::TrayAction {
                action: TrayAction::ReloadConfig,
                ..
            }
        ));
    }
    let cap = aero_backend_linux_wayland::protocol::MAX_BRIDGE_FRAME_BYTES;
    let mut large = tray("E");
    large.workspace_window_ids = vec![vec![5, 6]];
    large.workspace_window_tokens = vec![vec![93, 0]];
    large.workspace_labels.insert("E".into(), "x".repeat(cap));
    backend.update_tray_state(large.clone());
    large.workspace_labels.clear();
    assert!(matches!(read_command(&mut replacement).await,
        DaemonToGnomeBridge::UpdateTrayState { state } if *state == large));
    large.workspace_window_ids = vec![vec![u64::MAX; 55_000]];
    large.workspace_window_tokens = vec![vec![13; 55_000]];
    backend.update_tray_state(large);
    let DaemonToGnomeBridge::UpdateTrayState { state } = read_command(&mut replacement).await
    else {
        panic!("expected counts only")
    };
    assert_eq!(state.workspace_window_counts, [2]);
    assert_eq!(state.workspace_window_ids, [] as [Vec<u64>; 0]);
    assert_eq!(state.workspace_window_tokens, [] as [Vec<u64>; 0]);
    // A legacy snapshot at the line cap still fits when optional counts are omitted.
    let mut full = tray("large");
    full.workspace_window_counts.clear();
    let overhead = serde_json::to_vec(&DaemonToGnomeBridge::UpdateTrayState {
        state: Box::new(full.clone()),
    })
    .unwrap()
    .len();
    full.workspaces[0].push_str(&"x".repeat(cap - overhead));
    full.workspace_window_counts.push(1);
    backend.update_tray_state(full);
    let DaemonToGnomeBridge::UpdateTrayState { state } = read_command(&mut replacement).await
    else {
        panic!("expected compact menu");
    };
    assert_eq!(state.workspace_window_counts, [] as [usize; 0]);
    assert_eq!(state.workspaces[0].len(), 5 + cap - overhead);
    backend.shutdown();
}

async fn modal_replay(peer: &mut BufReader<UnixStream>, expected: &str) -> u64 {
    peer.write_all(b"{\"type\":\"Hello\",\"protocol_version\":1}\n")
        .await
        .unwrap();
    assert!(matches!(
        read_command(peer).await,
        DaemonToGnomeBridge::UpdateRuntimeConfig { .. }
    ));
    let DaemonToGnomeBridge::SetBindings {
        token,
        mode,
        use_modal_grab: true,
        ..
    } = read_command(peer).await
    else {
        panic!("expected modal replay");
    };
    assert_eq!(mode, expected);
    token
}

async fn binding_reply(peer: &mut BufReader<UnixStream>, token: u64, mode: &str, ok: bool) {
    let mut line = serde_json::to_vec(&GnomeBridgeToDaemon::BindingsResult {
        token,
        mode: mode.into(),
        ok,
        warnings: vec![],
    })
    .unwrap();
    line.push(b'\n');
    peer.write_all(&line).await.unwrap();
}

async fn send_live_replies(peer: &mut BufReader<UnixStream>) {
    // Wrong kinds in both directions, and a mode valid for a different token.
    peer.write_all(
        br#"{"type":"CloseResult","token":1,"closed":true}
{"type":"TitlesResult","token":1,"entries":[]}
{"type":"DebugInfoResult","token":1,"info":"wrong"}
{"type":"PointerPosition","token":1,"point":{"x":1,"y":2}}
{"type":"NativeWindowStateResult","token":1,"changed":true,"active":true}
"#,
    )
    .await
    .unwrap();
    binding_reply(peer, 2, "first", true).await;
    binding_reply(peer, 3, "Third", false).await;
    binding_reply(peer, 4, "third", true).await;
    peer.write_all(
        br#"{"type":"BindingsResult","token":2,"mode":"second","ok":false,"warnings":["denied"]}
{"type":"CloseResult","token":4,"closed":true}
"#,
    )
    .await
    .unwrap();
    binding_reply(peer, 1, "first", true).await;
    binding_reply(peer, 1, "first", false).await;
    binding_reply(peer, 2, "second", true).await;
}

async fn check_other_live_replies(
    backend: &GnomeBackend,
    peer: &mut BufReader<UnixStream>,
    events: &mut tokio::sync::mpsc::Receiver<PlatformEvent>,
) {
    use aero_platform::{CommandToken, NativeWindowStateOp, Point, RpcPayload};

    let handle = PlatformWindowHandle(7);
    backend.fetch_window_titles_async(CommandToken(5), vec![handle]);
    backend.dump_window_debug_info_async(CommandToken(6), handle);
    backend.query_pointer_position_async(CommandToken(7));
    backend.set_native_window_state_async(CommandToken(8), handle, NativeWindowStateOp::Minimize);
    assert!(matches!(
        read_command(peer).await,
        DaemonToGnomeBridge::FetchTitles { token: 5, .. }
    ));
    assert!(matches!(
        read_command(peer).await,
        DaemonToGnomeBridge::DumpDebugInfo { token: 6, .. }
    ));
    assert!(matches!(
        read_command(peer).await,
        DaemonToGnomeBridge::QueryPointer { token: 7 }
    ));
    assert!(matches!(
        read_command(peer).await,
        DaemonToGnomeBridge::SetNativeWindowState { token: 8, .. }
    ));
    for token in 5..=8 {
        binding_reply(peer, token, "third", true).await;
    }
    peer.write_all(
        br#"{"type":"TitlesResult","token":5,"entries":[{"window_id":7,"title":"title"}]}
{"type":"DebugInfoResult","token":6,"info":"debug"}
{"type":"PointerPosition","token":7,"point":{"x":1,"y":2}}
{"type":"NativeWindowStateResult","token":8,"changed":true,"active":false}
"#,
    )
    .await
    .unwrap();
    for (id, expected) in [
        (
            5,
            RpcPayload::WindowTitles(vec![(handle, Some("title".into()))]),
        ),
        (6, RpcPayload::WindowDebugInfo("debug".into())),
        (7, RpcPayload::PointerPosition(Point::new(1, 2))),
        (
            8,
            RpcPayload::NativeWindowStateApplied {
                changed: true,
                active: false,
            },
        ),
    ] {
        let Some(PlatformEvent::RpcResult { token, result, .. }) = events.recv().await else {
            panic!("missing RPC result for {id}");
        };
        assert_eq!(token, CommandToken(id));
        assert_eq!(result.unwrap(), expected);
    }
}

#[tokio::test]
async fn gnome_live_binding_reply_identity() {
    use aero_platform::{CommandToken, PlatformError, RpcPayload};

    let bus = PrivateDbus::start().await;
    let shell = bus.connect().await;
    let name = "io.aerogrid.test.LiveBindings";
    shell.request_name(name).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let map = |mode: &str| CompiledKeymap {
        mode: mode.into(),
        bindings: vec![],
    };
    let mut cfg = GnomeBackendConfig::new(dir.path().join("state"), map("main"));
    cfg.expected_shell_bus_name = name.into();
    cfg.include_system_lock_bus = false;
    let (sink, mut events) = tokio::sync::mpsc::channel(32);
    let backend = GnomeBackend::start(
        cfg,
        bus.connect().await,
        Arc::new(move |ev| {
            let _ = sink.try_send(ev);
        }),
    )
    .unwrap();
    let connect =
        async || BufReader::new(UnixStream::connect(backend.socket_path()).await.unwrap());
    let hello = b"{\"type\":\"Hello\",\"protocol_version\":1}\n";
    let mut peer = connect().await;
    peer.write_all(hello).await.unwrap();
    assert!(matches!(
        read_command(&mut peer).await,
        DaemonToGnomeBridge::UpdateRuntimeConfig { .. }
    ));
    assert!(matches!(
        read_command(&mut peer).await,
        DaemonToGnomeBridge::SetBindings { token: 0, .. }
    ));
    for (id, requested) in [(1, "first"), (2, "second"), (3, "third")] {
        backend.set_active_bindings_async(CommandToken(id), requested, Arc::new(map(requested)));
        assert!(matches!(read_command(&mut peer).await,
            DaemonToGnomeBridge::SetBindings { token, mode, .. }
                if token == id && mode == requested));
    }
    backend.close_window_async(CommandToken(4), PlatformWindowHandle(7), false);
    assert!(matches!(
        read_command(&mut peer).await,
        DaemonToGnomeBridge::CloseWindow { token: 4, .. }
    ));

    send_live_replies(&mut peer).await;
    drop(peer);

    tokio::time::timeout(Duration::from_secs(3), async {
        let mut next = async || events.recv().await.unwrap();
        assert!(matches!(
            next().await,
            PlatformEvent::BridgeReconnected { .. }
        ));
        let ev = next().await;
        assert!(
            matches!(&ev, PlatformEvent::RpcResult { token: CommandToken(2),
            result: Err(PlatformError::OsError(reason)), .. } if reason == "denied"),
            "{ev:?}"
        );
        assert!(matches!(
            next().await,
            PlatformEvent::RpcResult {
                token: CommandToken(4),
                result: Ok(RpcPayload::CloseDispatched { closed: true }),
                ..
            }
        ));
        assert!(
            matches!(next().await, PlatformEvent::RpcResult { token: CommandToken(1),
            result: Ok(RpcPayload::BindingsApplied { mode, .. }), .. } if mode == "first")
        );
        assert_retired(&mut events, 3).await;
        // A fresh Hello fences any extra completions from lease teardown.
        let mut replacement = connect().await;
        replacement.write_all(hello).await.unwrap();
        assert!(matches!(
            events.recv().await,
            Some(PlatformEvent::BridgeReconnected { .. })
        ));
        assert!(matches!(
            read_command(&mut replacement).await,
            DaemonToGnomeBridge::UpdateRuntimeConfig { .. }
        ));
        assert!(matches!(
            read_command(&mut replacement).await,
            DaemonToGnomeBridge::SetBindings { token: 0, .. }
        ));
        check_other_live_replies(&backend, &mut replacement, &mut events).await;
    })
    .await
    .unwrap();
    backend.shutdown();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn gnome_modal_replay_only_current_failure_exits() {
    use aero_platform::{CommandToken, RpcPayload};
    let bus = PrivateDbus::start().await;
    let shell = bus.connect().await;
    let name = "io.aerogrid.test.ModalReplay";
    shell.request_name(name).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let modal = |mode: &str| CompiledKeymap {
        mode: mode.into(),
        bindings: vec![CompiledBinding {
            id: 1,
            raw_notation: "h".into(),
            modifiers: KeyModifiers::empty(),
            logical_key: LogicalKey("h".into()),
            ansi_physical_key: PhysicalKey::H,
            repeatable: false,
        }],
    };
    let mut cfg = GnomeBackendConfig::new(dir.path().join("state"), modal("first"));
    cfg.expected_shell_bus_name = name.into();
    cfg.include_system_lock_bus = false;
    let (sink, mut events) = tokio::sync::mpsc::channel(32);
    let backend = GnomeBackend::start(
        cfg,
        bus.connect().await,
        Arc::new(move |ev| {
            let _ = sink.try_send(ev);
        }),
    )
    .unwrap();
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
    };
    let connect =
        async || BufReader::new(UnixStream::connect(backend.socket_path()).await.unwrap());
    let mut old = connect().await;
    assert_eq!(modal_replay(&mut old, "first").await, 0);
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    backend.set_active_bindings_async(CommandToken(144), "second", Arc::new(modal("second")));
    assert!(
        matches!(read_command(&mut old).await, DaemonToGnomeBridge::SetBindings { token: 144, mode, use_modal_grab: true, .. } if mode == "second")
    );
    binding_reply(&mut old, 0, "first", false).await;
    binding_reply(&mut old, 144, "second", true).await;
    let ev = next().await;
    assert!(
        matches!(&ev, PlatformEvent::RpcResult { token: CommandToken(144), result: Ok(RpcPayload::BindingsApplied { mode, .. }), .. } if mode == "second"),
        "stale replay displaced the live mode: {ev:?}"
    );

    // Replace a stream with a still-outstanding replay of the same mode.
    let stale = modal_replay(&mut old, "second").await;
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    let mut peer = connect().await;
    assert_eq!(modal_replay(&mut peer, "second").await, 0);
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeDragCancelled { .. }
    ));
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), old.fill_buf())
            .await
            .unwrap()
            .unwrap(),
        b""
    );
    binding_reply(&mut peer, stale, "second", false).await;
    binding_reply(&mut peer, 0, "first", false).await;
    let refresh = b"{\"type\":\"Hello\",\"protocol_version\":1,\"is_reconnect\":false}\n";
    peer.write_all(refresh).await.unwrap();
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));

    // A rejected live update must not disarm the actual installed replay.
    for epoch in 0..256 {
        backend.request_full_refresh(epoch);
    }
    backend.set_active_bindings_async(CommandToken(145), "third", Arc::new(modal("third")));
    assert!(matches!(
        next().await,
        PlatformEvent::RpcResult {
            token: CommandToken(145),
            result: Err(aero_platform::PlatformError::BridgeDisconnected),
            ..
        }
    ));
    for _ in 0..256 {
        assert!(matches!(
            read_command(&mut peer).await,
            DaemonToGnomeBridge::RequestFullRefresh { .. }
        ));
    }
    binding_reply(&mut peer, 0, "second", false).await;
    binding_reply(&mut peer, 0, "second", false).await;
    let PlatformEvent::GnomeBindingReplayFailed { permit: stale, .. } = next().await else {
        panic!("expected rollback");
    };

    // Repeated reconnect on one socket: same mode, distinct receipts.
    let a = modal_replay(&mut peer, "third").await;
    assert!(!stale.claim(), "new replay must revoke queued failure");
    let b = modal_replay(&mut peer, "third").await;
    assert!((1 << 52) <= a && a < b && b < (1 << 53));
    for _ in 0..2 {
        assert!(matches!(
            next().await,
            PlatformEvent::BridgeReconnected { .. }
        ));
    }
    binding_reply(&mut peer, a, "third", false).await;
    binding_reply(&mut peer, b, "third", true).await;
    binding_reply(&mut peer, b, "third", false).await;
    peer.write_all(refresh).await.unwrap();
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    for reserved in [0, a] {
        backend.set_active_bindings_async(CommandToken(reserved), "bad", Arc::new(modal("bad")));
        assert!(matches!(next().await, PlatformEvent::RpcResult {
            token: CommandToken(id), result: Err(_), ..
        } if id == reserved));
    }
    let current = modal_replay(&mut peer, "third").await;
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    binding_reply(&mut peer, current, "third", false).await;
    let PlatformEvent::GnomeBindingReplayFailed { permit, .. } = next().await else {
        panic!("expected current rollback");
    };
    peer.write_all(refresh).await.unwrap();
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    assert!(permit.claim());
    assert!(!permit.claim());
    let last = modal_replay(&mut peer, "third").await;
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeReconnected { .. }
    ));
    binding_reply(&mut peer, last, "third", false).await;
    let PlatformEvent::GnomeBindingReplayFailed { permit, .. } = next().await else {
        panic!("expected pending rollback");
    };
    let _replacement = UnixStream::connect(backend.socket_path()).await.unwrap();
    assert!(matches!(
        next().await,
        PlatformEvent::BridgeDragCancelled { .. }
    ));
    assert!(!permit.claim());
    backend.shutdown();
}

struct MockKWinScripting {
    loaded: Arc<Mutex<Vec<(String, String)>>>,
    unloaded: Arc<Mutex<Vec<String>>>,
}

#[interface(name = "org.kde.kwin.Scripting")]
impl MockKWinScripting {
    #[zbus(name = "loadScript")]
    fn load_script(&self, path: &str, name: &str) -> i32 {
        assert!(
            PathBuf::from(path).is_file(),
            "recovery script must exist on disk when loadScript runs"
        );
        self.loaded
            .lock()
            .unwrap()
            .push((path.to_owned(), name.to_owned()));
        42
    }

    #[zbus(name = "unloadScript")]
    fn unload_script(&self, name: &str) -> bool {
        self.unloaded.lock().unwrap().push(name.to_owned());
        true
    }
}

struct MockKWinScriptObj {
    ran: Arc<Mutex<u32>>,
    stopped: Arc<Mutex<u32>>,
}

#[interface(name = "org.kde.kwin.Script")]
impl MockKWinScriptObj {
    #[zbus(name = "run")]
    fn run(&self) {
        *self.ran.lock().unwrap() += 1;
    }

    #[zbus(name = "stop")]
    fn stop(&self) {
        *self.stopped.lock().unwrap() += 1;
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn kde_bridge_poll_supersession_push_batch_and_kwin_scripting_recovery() {
    let bus = PrivateDbus::start().await;
    let kwin_bus_name = "io.aerogrid.test.MockKWin";
    let bridge_bus_name = "io.aerogrid.test.KWinBridge";
    let kga_bus_name = "io.aerogrid.test.MockKGA";

    let kwin_conn = bus.connect().await;
    let loaded_scripts = Arc::new(Mutex::new(Vec::new()));
    let unloaded_scripts = Arc::new(Mutex::new(Vec::new()));
    let script_runs = Arc::new(Mutex::new(0u32));
    let script_stops = Arc::new(Mutex::new(0u32));
    kwin_conn
        .object_server()
        .at(
            "/Scripting",
            MockKWinScripting {
                loaded: Arc::clone(&loaded_scripts),
                unloaded: Arc::clone(&unloaded_scripts),
            },
        )
        .await
        .unwrap();
    kwin_conn
        .object_server()
        .at(
            "/Scripting/Script42",
            MockKWinScriptObj {
                ran: Arc::clone(&script_runs),
                stopped: Arc::clone(&script_stops),
            },
        )
        .await
        .unwrap();
    kwin_conn.request_name(kwin_bus_name).await.unwrap();
    // Also export empty `MockKGlobalAccelRoot` on `kga_bus_name` so `recover_kde_via_kwin_scripting`
    // succeeds strictly without swallowing cleanup errors (`R1-H4`)!
    let kga_conn = bus.connect().await;
    let recover_kga_state = Arc::new(Mutex::new(MockKgaState::default()));
    kga_conn
        .object_server()
        .at(
            KGLOBALACCEL_PATH,
            MockKGlobalAccelRoot {
                state: Arc::clone(&recover_kga_state),
            },
        )
        .await
        .unwrap();
    kga_conn
        .object_server()
        .at(
            "/component/aerogrid",
            MockKGlobalAccelComponent {
                state: Arc::clone(&recover_kga_state),
            },
        )
        .await
        .unwrap();
    kga_conn.request_name(kga_bus_name).await.unwrap();

    let daemon_conn = bus.connect().await;
    let events: Arc<Mutex<Vec<PlatformEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_clone = Arc::clone(&events);

    let mut cfg = KdeBackendConfig::new(CompiledKeymap::default());
    cfg.bridge_bus_name = bridge_bus_name.to_owned();
    cfg.kwin_bus_name = kwin_bus_name.to_owned();
    cfg.kglobalaccel_bus_name = kga_bus_name.to_owned();
    cfg.sni_watcher_bus_name = "io.aerogrid.test.NoWatcher".to_owned();
    cfg.include_system_lock_bus = false;

    let backend = KdeBackend::start_with_heartbeat(
        cfg,
        daemon_conn.clone(),
        Arc::new(move |ev| ev_clone.lock().unwrap().push(ev)),
        Duration::from_secs(2),
    )
    .await
    .expect("start KdeBackend");

    let proxy = Proxy::new(
        &kwin_conn,
        bridge_bus_name,
        KWIN_BRIDGE_OBJECT_PATH,
        "org.aerogrid.KWinBridge",
    )
    .await
    .unwrap();

    // 1. Initial `PollCommands(s)->s` carries monitors + 1 normal window + 1 `internal_window: true`
    //    overlay (which MUST be dropped by `classify_kde_wire_window`!).
    let init_req = KWinPollRequest {
        batch_floor: None,
        bridge_id: "kwin-test-1".to_owned(),
        daemon_epoch: 0,
        last_ack_seq: 0,
        monitors: Some(vec![sample_monitor()]),
        windows: Some(vec![
            KWinWindowWire {
                internal_id: "{aaa-111}".to_owned(),
                pid: 3001,
                resource_class: "konsole".to_owned(),
                resource_name: "konsole".to_owned(),
                desktop_file_name: "org.kde.konsole.desktop".to_owned(),
                title: "Konsole".to_owned(),
                normal_window: true,
                dialog: false,
                utility: false,
                popup_window: false,
                special_window: false,
                splash: false,
                dock: false,
                desktop_window: false,
                notification: false,
                osd: false,
                skip_taskbar: false,
                internal_window: false,
                transient: false,
                moveable: true,
                resizeable: true,
                full_screen: false,
                minimized: true,
                hidden_by_aerogrid: Some(true),
                is_xwayland: false,
                activities: Vec::new(),
                current_activity: None,
                wm_role: None,
                is_above: false,
                min_width: None,
                min_height: None,
                max_width: None,
                max_height: None,
                frame: Rect::new(0, 0, 800, 600),
            },
            KWinWindowWire {
                internal_id: "{internal-modal}".to_owned(),
                pid: 3000,
                resource_class: "kwin".to_owned(),
                resource_name: "modal".to_owned(),
                desktop_file_name: String::new(),
                title: String::new(),
                normal_window: true,
                dialog: false,
                utility: false,
                popup_window: false,
                special_window: false,
                splash: false,
                dock: false,
                desktop_window: false,
                notification: false,
                osd: false,
                skip_taskbar: false,
                internal_window: true,
                transient: false,
                moveable: true,
                resizeable: true,
                full_screen: false,
                minimized: true,
                hidden_by_aerogrid: Some(true),
                is_xwayland: false,
                activities: Vec::new(),
                current_activity: None,
                wm_role: None,
                is_above: false,
                min_width: None,
                min_height: None,
                max_width: None,
                max_height: None,
                frame: Rect::new(0, 0, 1, 1),
            },
        ]),
    };
    let resp_json: String = proxy
        .call(
            "PollCommands",
            &(serde_json::to_string(&init_req).unwrap(),),
        )
        .await
        .expect("initial PollCommands");
    let resp: KWinPollResponse = serde_json::from_str(&resp_json).unwrap();
    assert!(resp.daemon_epoch > 0);
    assert!(!resp.commands.is_empty(), "must replay UpdateRuntimeConfig");

    let live_handle = {
        let evs = events.lock().unwrap();
        let recon = evs
            .iter()
            .find_map(|e| match e {
                PlatformEvent::BridgeReconnected {
                    live_windows,
                    minimize_ownership_known: true,
                    ..
                } => Some(live_windows),
                _ => None,
            })
            .expect("BridgeReconnected");
        assert_eq!(recon.len(), 1, "internal_window MUST be filtered out");
        assert_eq!(recon[0].app_id, "org.kde.konsole");
        assert!(!recon[0].is_minimized);
        recon[0].handle
    };

    // 2. TRUE concurrent Poll 1 + Poll 2 `&self` non-stealing supersession + `last_ack_seq`
    //    replay buffer verification (`R2-C3`, `R1-C4`, `R1-H8`)!
    let poll_req_json = serde_json::to_string(&KWinPollRequest {
        batch_floor: None,
        bridge_id: "kwin-test-1".to_owned(),
        daemon_epoch: resp.daemon_epoch,
        last_ack_seq: resp.seq,
        monitors: None,
        windows: None,
    })
    .unwrap();
    let p1_proxy = proxy.clone();
    let p1_json = poll_req_json.clone();
    let mut poll1 = tokio::spawn(async move {
        p1_proxy
            .call::<_, _, String>("PollCommands", &(p1_json,))
            .await
    });
    // Authentication can finish in either order. Wait for the superseded
    // reply before dispatching a command to the remaining poll.
    let p2_proxy = proxy.clone();
    let p2_json = poll_req_json.clone();
    let mut poll2 = tokio::spawn(async move {
        p2_proxy
            .call::<_, _, String>("PollCommands", &(p2_json,))
            .await
    });
    let (superseded, pending) = tokio::time::timeout(Duration::from_millis(500), async {
        tokio::select! {
            reply = &mut poll1 => (reply, poll2),
            reply = &mut poll2 => (reply, poll1),
        }
    })
    .await
    .expect("one poll must wake immediately upon supersession");
    let p1_res = superseded.unwrap().expect("superseded poll");
    let p1_env: KWinPollResponse = serde_json::from_str(&p1_res).unwrap();
    assert!(p1_env.superseded, "poll1 MUST report superseded=true");
    assert!(
        p1_env.commands.is_empty(),
        "superseded poll1 MUST NOT steal queued commands"
    );

    // Dispatch `HideAndFocus` -> wakes parked Poll 2 immediately (well before 2s heartbeat)!
    backend.dispatch_hide_and_focus(
        1,
        vec![WindowHideOp {
            handle: live_handle,
            tx_gen: 5,
            topology_epoch: 1,
            method: HideMethod::WaylandMinimize,
            corner_attempt: None,
            resize_park: None,
            park_position: None,
            restore_rect: Rect::new(0, 0, 800, 600),
        }],
        Some(FocusOp {
            target: None,
            focus_gen: 2,
            raise: true,
        }),
    );
    let p2_res = tokio::time::timeout(Duration::from_millis(500), pending)
        .await
        .expect("poll2 must wake immediately on command push")
        .unwrap()
        .expect("poll2 ok");
    let p2_env: KWinPollResponse = serde_json::from_str(&p2_res).unwrap();
    assert!(!p2_env.superseded);
    assert_eq!(p2_env.commands.len(), 1);
    assert!(p2_env.seq > resp.seq);

    // Simulate dropped D-Bus reply: re-polling with stale `last_ack_seq == resp.seq` MUST replay
    // the exact unacked `HideAndFocus` command (`R1-C4`)!
    let replay_json: String = proxy
        .call("PollCommands", &(poll_req_json.clone(),))
        .await
        .expect("replay PollCommands");
    let replay_env: KWinPollResponse = serde_json::from_str(&replay_json).unwrap();
    assert_eq!(
        replay_env.commands.len(),
        1,
        "unacked command MUST be replayed until acknowledged via last_ack_seq"
    );

    // Negative cross-PID D-Bus caller auth test (`R1-H8`): a different-PID child process calling
    // `PollCommands` MUST be rejected with `AccessDenied`!
    let bus_addr = bus.address.clone();
    let dest_flag = format!("--dest={bridge_bus_name}");
    let unauthorized_out = tokio::task::spawn_blocking(move || {
        Command::new("dbus-send")
            .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
            .args([
                "--session",
                "--print-reply",
                &dest_flag,
                KWIN_BRIDGE_OBJECT_PATH,
                "org.aerogrid.KWinBridge.PollCommands",
                "string:{\"bridge_id\":\"evil\"}",
            ])
            .output()
    })
    .await
    .expect("join dbus-send auth probe task");
    if let Ok(out) = unauthorized_out {
        assert!(
            !out.status.success(),
            "different-PID caller MUST be rejected with AccessDenied"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("AccessDenied") || stderr.contains("rejected"),
            "expected AccessDenied, got: {stderr}"
        );
    }

    // 3. `PushEventBatch(s)->b` delivers `WindowHidden` & `FocusApplied` cleanly.
    let batch = KWinEventBatchRequest {
        batch_seq: None,
        bridge_id: "kwin-test-1".to_owned(),
        daemon_epoch: resp.daemon_epoch,
        events: vec![
            KWinBridgeEvent::WindowHidden {
                internal_id: "{aaa-111}".to_owned(),
                tx_gen: 5,
            },
            KWinBridgeEvent::FocusApplied {
                focus_gen: 2,
                internal_id: None,
            },
        ],
    };
    let push = async |request: &KWinEventBatchRequest| {
        proxy
            .call::<_, _, bool>(
                "PushEventBatch",
                &(serde_json::to_string(request).unwrap(),),
            )
            .await
            .expect("PushEventBatch")
    };
    let mut stale_epoch = batch.clone();
    stale_epoch.daemon_epoch += 1;
    let mut other = batch.clone();
    other.bridge_id = "kwin-test-2".into();
    let count = events.lock().unwrap().len();
    assert!(!push(&stale_epoch).await, "accepted obsolete daemon epoch");
    assert!(!push(&other).await, "accepted inactive script");
    stale_epoch.daemon_epoch = 0;
    assert!(!push(&stale_epoch).await, "accepted uninitialized epoch");
    assert_eq!(events.lock().unwrap().len(), count);
    assert!(push(&batch).await);
    let modal = KWinEventBatchRequest {
        events: ["Quit", "ToggleEnable", "ExitModeToMain"]
            .map(|action| KWinBridgeEvent::TrayAction {
                action: action.into(),
                workspace: None,
            })
            .into(),
        ..batch.clone()
    };
    assert!(push(&modal).await);
    let tray = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            PlatformEvent::TrayAction { action, .. } => Some(action.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tray, [TrayAction::ExitModeToMain]);
    assert!(events.lock().unwrap().iter().any(|e| matches!(
        e,
        PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::Hidden { tx_gen: 5, .. },
            ..
        }
    )));

    let mut windows = init_req.windows.clone().unwrap();
    windows[0].hidden_by_aerogrid = Some(false);
    let refresh = KWinEventBatchRequest {
        events: vec![KWinBridgeEvent::FullSnapshot {
            monitors: vec![sample_monitor()],
            windows,
        }],
        ..batch.clone()
    };
    assert!(push(&refresh).await);
    assert!(events.lock().unwrap().iter().any(|e| matches!(
        e,
        PlatformEvent::KWinFullRefresh { live_windows, minimize_ownership_known: true, .. }
            if live_windows.len() == 1 && live_windows[0].handle == live_handle
            && live_windows[0].is_minimized
    )));

    assert!(events.lock().unwrap().iter().any(|e| matches!(
        e,
        PlatformEvent::ApplyOutcome {
            outcome: ApplyOutcome::FocusApplied { focus_gen: 2, .. },
            ..
        }
    )));
    // All events in a KWin batch have exactly the same SimInstant.
    let gestures = serde_json::json!({
        "bridge_id": batch.bridge_id, "daemon_epoch": batch.daemon_epoch,
        "events": [
            {"type":"UserDragStarted","internal_id":"{aaa-111}","gesture_id":1},
            {"type":"UserDragStarted","internal_id":"{aaa-111}","gesture_id":2},
            {"type":"UserDragStarted","internal_id":"{aaa-111}","gesture_id":2},
            {"type":"UserDragEnded","internal_id":"{aaa-111}","gesture_id":1,"final_rect":{"x":4,"y":0,"width":10,"height":10}},
            {"type":"UserDragEnded","internal_id":"{aaa-111}","gesture_id":3,"final_rect":{"x":5,"y":0,"width":10,"height":10}},
            {"type":"UserDragStarted","internal_id":"{aaa-111}","gesture_id":3},
            {"type":"UserDragEnded","internal_id":"{unknown}","gesture_id":4,"final_rect":{"x":5,"y":0,"width":10,"height":10}},
            {"type":"UserDragStarted","internal_id":"{aaa-111}","gesture_id":4},
            {"type":"UserDragStarted","internal_id":"{aaa-111}","gesture_id":9_007_199_254_740_992_u64},
            {"type":"UserDragEnded","internal_id":"{aaa-111}","final_rect":{"x":6,"y":0,"width":10,"height":10}},
            {"type":"UserDragEnded","internal_id":"{aaa-111}","gesture_id":2,"final_rect":{"x":77,"y":0,"width":10,"height":10}},
            {"type":"UserDragStarted","internal_id":"{aaa-111}","gesture_id":1}
        ]
    });
    let before = events.lock().unwrap().len();
    assert!(
        proxy
            .call::<_, _, bool>("PushEventBatch", &(gestures.to_string(),))
            .await
            .unwrap()
    );
    assert_gesture_order(&events.lock().unwrap()[before..], false, true);
    let _: String = proxy
        .call(
            "PollCommands",
            &(serde_json::to_string(&init_req).unwrap(),),
        )
        .await
        .unwrap();
    let before = events.lock().unwrap().len();
    let mut retry: KWinEventBatchRequest = serde_json::from_value(gestures).unwrap();
    assert!(push(&retry).await);
    assert_eq!(
        events.lock().unwrap().len(),
        before,
        "snapshot reopened replay"
    );
    let mut replacement = init_req.clone();
    replacement.bridge_id.clone_from(&other.bridge_id);
    let accepted: String = proxy
        .call(
            "PollCommands",
            &(serde_json::to_string(&replacement).unwrap(),),
        )
        .await
        .unwrap();
    let accepted: KWinPollResponse = serde_json::from_str(&accepted).unwrap();
    backend.request_full_refresh(87);
    let count = events.lock().unwrap().len();
    assert!(!push(&batch).await, "retired bridge reclaimed event stream");
    let late: String = proxy.call("PollCommands", &(poll_req_json,)).await.unwrap();
    let late: KWinPollResponse = serde_json::from_str(&late).unwrap();
    assert!(
        late.superseded && late.commands.is_empty(),
        "retired poll became active"
    );
    let replay: String = proxy
        .call(
            "PollCommands",
            &(serde_json::to_string(&init_req).unwrap(),),
        )
        .await
        .unwrap();
    let replay: KWinPollResponse = serde_json::from_str(&replay).unwrap();
    assert!(
        replay.superseded && replay.commands.is_empty(),
        "retired snapshot reclaimed ownership"
    );
    let current = KWinPollRequest {
        batch_floor: None,
        bridge_id: other.bridge_id.clone(),
        daemon_epoch: accepted.daemon_epoch,
        last_ack_seq: accepted.seq,
        monitors: None,
        windows: None,
    };
    let queued: String = proxy
        .call("PollCommands", &(serde_json::to_string(&current).unwrap(),))
        .await
        .unwrap();
    let queued: KWinPollResponse = serde_json::from_str(&queued).unwrap();
    assert!(matches!(
        queued.commands.as_slice(),
        [aero_backend_linux_wayland::protocol::KWinCommand::RequestFullRefresh { epoch: 87 }]
    ));
    assert!(!push(&batch).await);
    assert_eq!(events.lock().unwrap().len(), count);
    assert!(push(&other).await);
    assert_eq!(events.lock().unwrap().len(), count + 2);
    retry.bridge_id.clone_from(&other.bridge_id);
    assert!(push(&retry).await);
    assert_gesture_order(&events.lock().unwrap()[count + 2..], false, true);

    // 4. `recover_kde_via_kwin_scripting` creates exclusive 0600 script, runs & unloads it, and deletes temp file (`R2-C5`).
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("kde-recover-state");
    let (script_id, _cleaned) =
        recover_kde_via_kwin_scripting(&daemon_conn, kwin_bus_name, kga_bus_name, &state_dir)
            .await
            .expect("recover_kde_via_kwin_scripting");
    assert_eq!(script_id, 42);
    assert_eq!(*script_runs.lock().unwrap(), 1);
    assert_eq!(*script_stops.lock().unwrap(), 1);
    let loaded = loaded_scripts.lock().unwrap();
    assert_eq!(loaded.len(), 1);
    assert!(
        !PathBuf::from(&loaded[0].0).exists(),
        "temporary recovery script MUST be deleted after execution"
    );
    assert_eq!(unloaded_scripts.lock().unwrap().len(), 1);

    backend.shutdown();
}

#[path = "support/kga.rs"]
mod kga;
use kga::{MockKGlobalAccelComponent, MockKGlobalAccelRoot, MockKgaState, serve_kglobalaccel};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn kde_kglobalaccel_enforces_0x6_4int_arrays_conflict_detection_signal_and_3step_cleanup() {
    use aero_platform::CommandToken;
    const PRESS: &str = "globalShortcutPressed";
    const REPEAT: &str = "globalShortcutRepeated";
    const RELEASE: &str = "globalShortcutReleased";
    async fn signal(conn: &zbus::Connection, dest: Option<&str>, member: &str, action: &str) {
        conn.emit_signal(
            dest,
            "/component/aerogrid",
            "org.kde.kglobalaccel.Component",
            member,
            &(KGLOBALACCEL_COMPONENT, action, 123_i64),
        )
        .await
        .unwrap();
    }
    let bus = PrivateDbus::start().await;
    let service = "io.aerogrid.test.KGlobalAccel";
    let kga_state = Arc::new(Mutex::new(MockKgaState::default()));

    let srv_conn = bus.connect().await;
    srv_conn
        .object_server()
        .at(
            KGLOBALACCEL_PATH,
            MockKGlobalAccelRoot {
                state: Arc::clone(&kga_state),
            },
        )
        .await
        .unwrap();
    srv_conn
        .object_server()
        .at(
            "/component/aerogrid",
            MockKGlobalAccelComponent {
                state: Arc::clone(&kga_state),
            },
        )
        .await
        .unwrap();
    srv_conn.request_name(service).await.unwrap();

    let client_conn = bus.connect().await;
    let bindings = vec![
        CompiledBinding {
            id: 1,
            raw_notation: "alt-h".to_owned(),
            modifiers: KeyModifiers::ALT,
            logical_key: LogicalKey("h".to_owned()),
            ansi_physical_key: PhysicalKey::H,
            repeatable: true,
        },
        CompiledBinding {
            id: 2,
            raw_notation: "super-1".to_owned(),
            modifiers: KeyModifiers::SUPER,
            logical_key: LogicalKey("1".to_owned()),
            ansi_physical_key: PhysicalKey::Digit1,
            repeatable: false,
        },
        CompiledBinding {
            id: 3,
            raw_notation: "j".to_owned(),
            modifiers: KeyModifiers::empty(),
            logical_key: LogicalKey("j".to_owned()),
            ansi_physical_key: PhysicalKey::J,
            repeatable: true,
        },
        CompiledBinding {
            id: 4,
            raw_notation: "alt-k".to_owned(),
            modifiers: KeyModifiers::ALT,
            logical_key: LogicalKey("k".to_owned()),
            ansi_physical_key: PhysicalKey::K,
            repeatable: false,
        },
    ];

    // 0. Assert exact D-Bus wire signature `a(ai)` matching real KDE Plasma 6 `kglobalacceld` (`R1-C1`)!
    assert_eq!(<KGlobalAccelKeySeqList as zbus::Type>::SIGNATURE, "a(ai)");

    let report = register_mode_shortcuts(&client_conn, service, "main", &bindings, false, false)
        .await
        .expect("register_mode_shortcuts");

    // 1. Bare `j` refused with warning; `super-1` conflicted & unregistered -> 2 warnings total, 2 registered (`R1-L4`).
    assert_eq!(report.registered, 2);
    assert_eq!(report.action_to_binding.len(), 2);
    let action = format!(
        "_k_session:{}{}:mode-main-id-1",
        client_conn.server_guid(),
        client_conn.unique_name().unwrap()
    );
    let barrier = action.replace("-id-1", "-id-4");
    assert_eq!(report.action_to_binding[&action].binding_id, 1);
    assert_eq!(report.warnings.len(), 2, "warnings: {:?}", report.warnings);
    assert!(report.warnings.iter().any(|w| w.contains("bare key 'j'")));
    assert!(report.warnings.iter().any(|w| w.contains("conflicted")));

    // 2. EVERY `setShortcutKeys` call strictly passed `a(ai)` 4-int `[(combo, 0, 0, 0)]` AND flag `0x6`!
    {
        let st = kga_state.lock().unwrap();
        assert_eq!(st.set_calls.len(), 3);
        for (_, seqs, flags) in &st.set_calls {
            assert_eq!(*flags, KGLOBALACCEL_FLAGS_SET_PRESENT_NO_AUTOLOADING);
            assert_eq!(*flags, 0x6);
            assert_eq!(seqs.len(), 1);
            assert_eq!(seqs[0].0.len(), 4);
            assert_eq!(&seqs[0].0[1..], &[0, 0, 0]);
        }
    }

    // 3. `globalShortcutPressed(s, s, i64)` signal fires ONLY when sent by `service`'s live owner;
    //    spoofed signals from an unrelated bus connection MUST be rejected (`R1-H2`)!
    let action_map = Arc::new(Mutex::new(KGlobalAccelActionMap::new(
        "main".into(),
        None,
        report.action_to_binding,
    )));
    let fired = Arc::new(Mutex::new(Vec::new()));
    let fired_clone = Arc::clone(&fired);
    let pause = Arc::new(Mutex::new(None::<std::sync::mpsc::Receiver<()>>));
    let listener_pause = Arc::clone(&pause);
    let listener = spawn_kglobalaccel_listener(
        client_conn.clone(),
        service.to_owned(),
        Arc::clone(&action_map),
        Arc::new(move |ev| {
            if let PlatformEvent::HotkeyRepeat {
                permit,
                registration: None,
                ..
            } = &ev
            {
                assert!(permit.claim());
                assert!(!permit.claim());
            }
            let paused = listener_pause.lock().unwrap().take();
            fired_clone.lock().unwrap().push(ev);
            if let Some(wait) = paused {
                tokio::task::block_in_place(|| wait.recv_timeout(Duration::from_secs(5)).unwrap());
            }
        }),
        Arc::new(|| SimInstant(42)),
    );
    let press = |binding_id| PlatformEvent::HotkeyTriggered {
        binding_id,
        at: SimInstant(42),
    };
    let drain_to_barrier = || async {
        signal(&srv_conn, None, PRESS, &barrier).await;
        wait_until(Duration::from_secs(2), || {
            fired.lock().unwrap().last() == Some(&press(4))
        })
        .await;
        std::mem::take(&mut *fired.lock().unwrap())
    };
    // Wait for the asynchronous subscription, then drain all readiness probes.
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        while fired.lock().unwrap().is_empty() {
            tick.tick().await;
            signal(&srv_conn, None, PRESS, &action).await;
        }
    })
    .await
    .unwrap();
    let probes = drain_to_barrier().await;
    assert!(probes[..probes.len() - 1].iter().all(|ev| *ev == press(1)));

    // Unicast bypasses bus match rules: both the sender and the authority
    // announcing ownership changes must be checked in the listener itself.
    let spoofer = bus.connect().await;
    let dest = Some(client_conn.unique_name().unwrap().as_str());
    signal(&srv_conn, None, PRESS, &action).await;
    wait_until(Duration::from_secs(2), || !fired.lock().unwrap().is_empty()).await;
    signal(&spoofer, dest, REPEAT, &action).await;
    spoofer
        .emit_signal(
            dest,
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            &(
                service,
                srv_conn.unique_name().unwrap().as_str(),
                spoofer.unique_name().unwrap().as_str(),
            ),
        )
        .await
        .unwrap();
    signal(&spoofer, dest, REPEAT, &action).await;
    signal(&spoofer, dest, PRESS, &action).await;
    spoofer
        .request_name("io.aerogrid.test.SpoofBarrier")
        .await
        .unwrap();
    for member in [REPEAT, REPEAT, RELEASE, REPEAT] {
        signal(&srv_conn, None, member, &action).await;
    }
    let events = drain_to_barrier().await;
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(events[0], press(1));
    for event in &events[1..3] {
        assert!(
            matches!(event, PlatformEvent::HotkeyRepeat { binding_id: 1, mode, registration: None, at: SimInstant(42), .. } if mode == "main")
        );
    }
    // One-shot holds never repeat; a replaced map cannot inherit the old hold,
    // even if KDE reuses the exact same action name and it is still repeatable.
    let (resume, wait) = std::sync::mpsc::sync_channel(1);
    *pause.lock().unwrap() = Some(wait);
    signal(&srv_conn, None, REPEAT, &barrier).await;
    signal(&srv_conn, None, PRESS, &action).await;
    wait_until(Duration::from_secs(2), || !fired.lock().unwrap().is_empty()).await;
    // Queue both signals behind the paused listener, before the same connection
    // receives the replacement's setShortcutKeys reply for this exact name.
    for member in [PRESS, REPEAT] {
        signal(&srv_conn, None, member, &action).await;
    }
    let updated = register_mode_shortcuts(&client_conn, service, "main", &bindings, false, false)
        .await
        .unwrap();
    *action_map.lock().unwrap() = KGlobalAccelActionMap::new(
        "main".into(),
        Some(CommandToken(7)),
        updated.action_to_binding,
    );
    resume.send(()).unwrap();
    for member in [REPEAT, PRESS, REPEAT] {
        signal(&srv_conn, None, member, &action).await;
    }
    let events = drain_to_barrier().await;
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(events[0..2], [press(1), press(1)]);
    assert!(
        matches!(&events[2], PlatformEvent::HotkeyRepeat { binding_id: 1, mode, registration: Some(CommandToken(7)), at: SimInstant(42), .. } if mode == "main")
    );
    // Transfer the actual bus name mid-hold. The new owner cannot continue
    // the old press, and a directed message from the previous owner is stale.
    for member in [PRESS, REPEAT] {
        signal(&srv_conn, None, member, &action).await;
    }
    wait_until(Duration::from_secs(2), || fired.lock().unwrap().len() == 2).await;
    srv_conn.release_name(service).await.unwrap();
    spoofer.request_name(service).await.unwrap();
    signal(&srv_conn, dest, PRESS, &action).await;
    signal(&spoofer, None, REPEAT, &action).await;
    signal(&spoofer, None, PRESS, &barrier).await;
    wait_until(Duration::from_secs(2), || {
        fired.lock().unwrap().last() == Some(&press(4))
    })
    .await;
    {
        let events = fired.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert!(
            matches!(&events[1], PlatformEvent::HotkeyRepeat { permit, .. } if !permit.claim())
        );
    }
    listener.abort();
    spoofer.release_name(service).await.unwrap();
    srv_conn.request_name(service).await.unwrap();

    // 4. 3-step cleanup unregisters remaining active action and calls `cleanUp()` (`R1-C2`).
    let removed = cleanup_aerogrid_shortcuts(&client_conn, service)
        .await
        .expect("cleanup");
    assert_eq!(removed, 2);
    let st = kga_state.lock().unwrap();
    assert!(st.cleanup_calls >= 1);
    assert!(st.unregistered.len() >= 2);
}

#[tokio::test]
async fn kwin_shutdown_cleans_up_after_inflight_shortcut_replay() {
    use aero_backend_linux_wayland::kde::KWIN_BRIDGE_BUS_NAME;
    use aero_backend_linux_wayland::protocol::KWinCommand;
    use serde_json::json;

    let bus = PrivateDbus::start().await;
    let kwin = bus.connect().await;
    kwin.request_name("org.kde.KWin").await.unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    let state = Arc::new(Mutex::new(MockKgaState {
        pause_registration: Some(gate.clone()),
        ..MockKgaState::default()
    }));
    let _kga = serve_kglobalaccel(&bus, state.clone()).await;
    let mut cfg = KdeBackendConfig::new(CompiledKeymap {
        mode: "main".into(),
        bindings: vec![CompiledBinding {
            id: 1,
            raw_notation: "alt-h".into(),
            modifiers: KeyModifiers::ALT,
            logical_key: LogicalKey("h".into()),
            ansi_physical_key: PhysicalKey::H,
            repeatable: true,
        }],
    });
    cfg.include_system_lock_bus = false;
    let backend = KdeBackend::start(cfg, bus.connect().await, Arc::new(|_| {}))
        .await
        .unwrap();
    let proxy = Proxy::new(
        &kwin,
        KWIN_BRIDGE_BUS_NAME,
        KWIN_BRIDGE_OBJECT_PATH,
        KWIN_BRIDGE_BUS_NAME,
    )
    .await
    .unwrap();
    let poll = async |request: serde_json::Value| {
        let response: String = proxy
            .call("PollCommands", &(request.to_string(),))
            .await
            .unwrap();
        serde_json::from_str::<KWinPollResponse>(&response).unwrap()
    };
    let snapshot =
        |floor: u64| json!({"bridge_id":"fixture","batch_floor":floor,"monitors":[],"windows":[]});
    let _ = poll(snapshot(1)).await;
    wait_until(Duration::from_secs(2), || {
        state.lock().unwrap().pause_registration.is_none()
    })
    .await;
    // A second snapshot queues a newer registration behind the first.
    let replay = poll(snapshot(2)).await;
    let worker = backend.clone();
    let mut restore = tokio::task::spawn_blocking(move || {
        worker.restore_all_windows_blocking(&[], Duration::from_secs(3))
    });
    let response = poll(
        json!({"bridge_id":"fixture","daemon_epoch":replay.daemon_epoch,
        "last_ack_seq":replay.seq}),
    )
    .await;
    assert!(matches!(
        response.commands.as_slice(),
        [KWinCommand::RestoreAll { .. }]
    ));
    // A discarded restore still requires cleanup.
    let final_replay = poll(snapshot(3)).await;
    // While registration owns the lock, the old 500 ms cutoff must not
    // cancel cleanup before the caller's overall shutdown deadline.
    let early = tokio::time::timeout(Duration::from_millis(650), &mut restore).await;
    gate.notify_one();
    assert!(early.is_err(), "shutdown returned before shortcut cleanup");
    assert!(
        final_replay.commands.iter().any(|cmd| matches!(
            cmd,
            KWinCommand::UpdateRuntimeConfig {
                wm_active: false,
                ..
            }
        )),
        "same-script resnapshot reactivated the window manager"
    );
    assert_eq!(restore.await.unwrap().failed, 1);
    let st = state.lock().unwrap();
    assert_eq!(
        st.set_calls.len(),
        1,
        "queued registration survived shutdown"
    );
    assert_eq!(st.registered_actions, Vec::<String>::new());
    assert_eq!(st.unregistered.len(), 1);
}

struct MockSniWatcher {
    registered: Arc<Mutex<Vec<String>>>,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl MockSniWatcher {
    fn register_status_notifier_item(&self, service: &str) {
        self.registered.lock().unwrap().push(service.to_owned());
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sni_tray_exports_argb32_pixmap_dbusmenu_and_forwards_clicks() {
    let bus = PrivateDbus::start().await;
    let watcher_name = "io.aerogrid.test.StatusNotifierWatcher";
    let registered = Arc::new(Mutex::new(Vec::new()));

    let watcher_conn = bus.connect().await;
    watcher_conn
        .object_server()
        .at(
            "/StatusNotifierWatcher",
            MockSniWatcher {
                registered: Arc::clone(&registered),
            },
        )
        .await
        .unwrap();
    watcher_conn.request_name(watcher_name).await.unwrap();

    let tray_conn = bus.connect().await;
    let actions = Arc::new(Mutex::new(Vec::<TrayAction>::new()));
    let actions_clone = Arc::clone(&actions);

    let handle = SniTrayHandle::start(
        tray_conn.clone(),
        watcher_name.to_owned(),
        false,
        Arc::new(move |ev| {
            if let PlatformEvent::TrayAction { action, .. } = ev {
                actions_clone.lock().unwrap().push(action);
            }
        }),
        Arc::new(|| SimInstant(1)),
    )
    .await
    .expect("start SniTrayHandle");

    wait_until(Duration::from_secs(2), || {
        registered.lock().unwrap().len() == 1
    })
    .await;
    let mut state = TrayMenuState {
        active_workspace: "2".to_owned(),
        active_mode: Some("service".to_owned()),
        enabled: true,
        workspaces: vec!["1".to_owned(), "2".to_owned()],
        focused_monitor_id: Some("mon-0".to_owned()),
        wal_warning: Some("disk full".to_owned()),
        ..Default::default()
    };
    let app = |id: &str, name: &str, count, token| aero_platform::backend::TrayApp {
        id: id.into(),
        name: name.into(),
        count,
        pid: 123,
        token,
        floating: token == 77,
        workspace: (token == 77).then(|| "1".into()),
    };
    state.workspace_labels.insert("1".into(), "Music".into());
    state.mac.by_workspace.insert(
        "2".into(),
        vec![
            app("org.kde.kate", "Kate", 2, 77),
            app("/private/application", "Not a theme key", 1, 0),
        ],
    );
    handle.update_state(state.clone()).await;

    let tray_unique = tray_conn.unique_name().unwrap().as_str().to_owned();
    let sni_proxy = Proxy::new(
        &watcher_conn,
        tray_unique.as_str(),
        SNI_OBJECT_PATH,
        "org.kde.StatusNotifierItem",
    )
    .await
    .unwrap();
    let title: String = sni_proxy.get_property("Title").await.unwrap();
    assert!(title.contains("2 [service]"), "title={title}");
    let pixmap: Vec<(i32, i32, Vec<u8>)> = sni_proxy.get_property("IconPixmap").await.unwrap();
    assert_eq!(pixmap.len(), 1);
    assert_eq!(pixmap[0].0, 24);
    assert_eq!(pixmap[0].1, 24);
    assert_eq!(pixmap[0].2.len(), 24 * 24 * 4);

    let menu_proxy = Proxy::new(
        &watcher_conn,
        tray_unique.as_str(),
        DBUSMENU_OBJECT_PATH,
        "com.canonical.dbusmenu",
    )
    .await
    .unwrap();
    let (_rev, root_node): (u32, DbusMenuNode) = menu_proxy
        .call("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
        .await
        .unwrap();
    assert_eq!(root_node.0, 0);
    let children = |node: DbusMenuNode| {
        node.2
            .into_iter()
            .map(|v| DbusMenuNode::try_from(v).unwrap())
            .collect::<Vec<_>>()
    };
    let root = children(root_node);
    let prop = |node: &DbusMenuNode, key: &str| <&str>::try_from(&node.1[key]).unwrap().to_owned();
    assert_eq!(root.len(), 14);
    assert_eq!(prop(&root[5], "label"), "2    Kate ×2, Not a theme key ×1");
    assert_eq!(prop(&root[5], "icon-name"), "org.kde.kate");
    assert_eq!(i32::try_from(&root[5].1["toggle-state"]).unwrap(), 1);
    assert_eq!(prop(&root[6], "label"), "Empty Workspaces");
    assert_eq!(prop(&root[6], "children-display"), "submenu");
    let (_, empty): (u32, DbusMenuNode) = menu_proxy
        .call("GetLayout", &(root[6].0, 1i32, vec!["label"]))
        .await
        .unwrap();
    let empty = children(empty);
    assert_eq!(empty.len(), 1);
    assert_eq!(prop(&empty[0], "label"), "[1] Music");
    assert_eq!(empty[0].1.len(), 1);
    assert_eq!(empty[0].0, 100);
    let (_, shallow): (u32, DbusMenuNode) = menu_proxy
        .call("GetLayout", &(0i32, 1i32, Vec::<String>::new()))
        .await
        .unwrap();
    assert!(children(shallow).iter().all(|entry| entry.2.is_empty()));
    assert_eq!(prop(&root[9], "label"), "Settings…");
    assert_eq!(prop(&root[10], "label"), "App Rules…");
    assert_eq!(prop(&root[11], "label"), "Recover Windows");

    // `GetGroupProperties` MUST return real item properties (`R1-M6`)!
    let group_props: Vec<(i32, std::collections::HashMap<String, zbus::OwnedVariant>)> = menu_proxy
        .call(
            "GetGroupProperties",
            &(vec![1i32, 6i32, 100], vec!["label".to_owned()]),
        )
        .await
        .unwrap();
    assert_eq!(group_props.len(), 3);

    // Simulate Plasma panel restart (`NameOwnerChanged`): releasing and re-acquiring
    // `watcher_name` MUST trigger automatic re-registration (`R1-H8`)!
    watcher_conn.release_name(watcher_name).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    watcher_conn.request_name(watcher_name).await.unwrap();
    wait_until(Duration::from_secs(2), || {
        registered.lock().unwrap().len() >= 2
    })
    .await;

    // All peers (including the watcher) have the same PID and UID here.
    let role = "org.kde.plasmashell";
    let panel = bus.connect().await;
    let panel_menu = Proxy::new(
        &panel,
        tray_unique.as_str(),
        DBUSMENU_OBJECT_PATH,
        "com.canonical.dbusmenu",
    )
    .await
    .unwrap();
    let panel_item = Proxy::new(
        &panel,
        tray_unique.as_str(),
        SNI_OBJECT_PATH,
        "org.kde.StatusNotifierItem",
    )
    .await
    .unwrap();
    let denied = |result: zbus::Result<()>| {
        assert!(
            matches!(
                result,
                Err(zbus::Error::FDO(ref err))
                    if matches!(err.as_ref(), zbus::fdo::Error::AccessDenied(..))
            ),
            "{result:?}"
        );
    };
    let click = (5i32, "clicked", Value::from(""), 0u32);
    denied(menu_proxy.call("Event", &click).await);
    panel.request_name(role).await.unwrap();
    denied(sni_proxy.call("Activate", &(0i32, 0i32)).await);
    for id in [1, 2, 4, 5, 14, 15, 100] {
        denied(
            menu_proxy
                .call("Event", &(id, "clicked", Value::from(""), 0u32))
                .await,
        );
    }
    assert!(actions.lock().unwrap().is_empty());
    panel_item
        .call::<_, _, ()>("Activate", &(0i32, 0i32))
        .await
        .unwrap();
    panel_menu.call::<_, _, ()>("Event", &click).await.unwrap();
    panel.release_name(role).await.unwrap();
    watcher_conn.request_name(role).await.unwrap();
    denied(panel_menu.call("Event", &click).await);
    denied(panel_item.call("Activate", &(0i32, 0i32)).await);
    // The replacement is now the current owner. Reordering preserves click targets.
    state.workspaces.reverse();
    handle.update_state(state.clone()).await;
    let _: () = menu_proxy
        .call("Event", &(100i32, "clicked", Value::from(""), 0u32))
        .await
        .unwrap();
    let _: () = menu_proxy
        .call("Event", &(1i32, "clicked", Value::from(""), 0u32))
        .await
        .unwrap();

    let send_click = async |id: i32| {
        menu_proxy
            .call::<_, _, ()>("Event", &(id, "clicked", Value::from(""), 0u32))
            .await
            .unwrap();
    };
    send_click(14).await;
    send_click(15).await;
    // A removed workspace's old ID must stay inert even after the menu refreshes.
    state.workspaces[1] = "3".into();
    handle.update_state(state.clone()).await;
    let _: (u32, DbusMenuNode) = menu_proxy
        .call("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
        .await
        .unwrap();
    send_click(100).await;
    state.enabled = false;
    handle.update_state(state).await;
    send_click(root[5].0).await;
    send_click(1).await;
    send_click(3).await;
    send_click(14).await;
    send_click(15).await;
    assert_eq!(
        actions.lock().unwrap().as_slice(),
        &[
            TrayAction::ToggleEnable,
            TrayAction::Quit,
            TrayAction::SwitchWorkspace("1".to_owned()),
            TrayAction::ExitModeToMain,
            TrayAction::EditConfig,
            TrayAction::OpenAppRules,
            TrayAction::EditConfig,
            TrayAction::OpenAppRules,
        ]
    );
    drop(handle);
}

#[tokio::test]
async fn plasma_role_without_uid_lookup_cannot_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("session.conf");
    std::fs::write(
        &config,
        r#"<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>
        <policy context="default"><allow user="*"/><allow own="*"/>
        <allow send_destination="*"/><allow receive_sender="*"/>
        <deny send_destination="org.freedesktop.DBus" send_interface="org.freedesktop.DBus"
            send_member="GetConnectionUnixUser"/></policy></busconfig>"#,
    )
    .unwrap();
    let bus = PrivateDbus::with_policy(&format!("--config-file={}", config.display())).await;
    let tray = bus.connect().await;
    let panel = bus.connect().await;
    panel.request_name("org.kde.plasmashell").await.unwrap();
    let _handle = SniTrayHandle::start(
        tray.clone(),
        "org.kde.StatusNotifierWatcher".into(),
        false,
        Arc::new(|_| panic!("unverified dispatch")),
        Arc::new(|| SimInstant(1)),
    )
    .await
    .unwrap();
    let proxy = Proxy::new(
        &panel,
        tray.unique_name().unwrap().as_str(),
        DBUSMENU_OBJECT_PATH,
        "com.canonical.dbusmenu",
    )
    .await
    .unwrap();
    let result = proxy
        .call::<_, _, ()>("Event", &(5i32, "clicked", Value::from(""), 0u32))
        .await;
    assert!(matches!(
        result,
        Err(zbus::Error::FDO(err))
            if matches!(err.as_ref(), zbus::fdo::Error::AccessDenied(..))
    ));
}

struct MockScreenSaver;

#[interface(name = "org.gnome.ScreenSaver")]
impl MockScreenSaver {
    #[zbus(signal)]
    async fn active_changed(emitter: &SignalEmitter<'_>, active: bool) -> zbus::Result<()>;
}

struct MockFreedesktopScreenSaver;

#[interface(name = "org.freedesktop.ScreenSaver")]
impl MockFreedesktopScreenSaver {
    #[zbus(signal)]
    async fn active_changed(emitter: &SignalEmitter<'_>, active: bool) -> zbus::Result<()>;
}

#[tokio::test]
async fn lock_watcher_receives_screensaver_signals_and_deduplicates_across_interfaces() {
    let bus = PrivateDbus::start().await;
    let emitter_conn = bus.connect().await;
    emitter_conn
        .object_server()
        .at("/org/gnome/ScreenSaver", MockScreenSaver)
        .await
        .unwrap();
    emitter_conn
        .object_server()
        .at("/ScreenSaver", MockFreedesktopScreenSaver)
        .await
        .unwrap();

    let watch_conn = bus.connect().await;
    let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen_clone = Arc::clone(&seen);
    let emitter = LockStateEmitter::new(
        Arc::new(move |ev| match ev {
            PlatformEvent::SessionLocked { .. } => seen_clone.lock().unwrap().push(true),
            PlatformEvent::SessionUnlocked { .. } => seen_clone.lock().unwrap().push(false),
            _ => {}
        }),
        Arc::new(|| SimInstant(10)),
        None,
    );
    let tasks = spawn_lock_watchers(watch_conn, emitter, false);
    tokio::time::sleep(Duration::from_millis(60)).await;

    let gnome_ss = emitter_conn
        .object_server()
        .interface::<_, MockScreenSaver>("/org/gnome/ScreenSaver")
        .await
        .unwrap();
    let fdo_ss = emitter_conn
        .object_server()
        .interface::<_, MockFreedesktopScreenSaver>("/ScreenSaver")
        .await
        .unwrap();

    MockScreenSaver::active_changed(gnome_ss.signal_emitter(), true)
        .await
        .unwrap();
    // Duplicate lock signal on `org.freedesktop.ScreenSaver` MUST NOT double-emit `SessionLocked`,
    // AND unlocking only ONE source while another source remains locked MUST NOT prematurely emit
    // `SessionUnlocked` (bitmask tracking, `R1-H1`)!
    MockFreedesktopScreenSaver::active_changed(fdo_ss.signal_emitter(), true)
        .await
        .unwrap();
    MockFreedesktopScreenSaver::active_changed(fdo_ss.signal_emitter(), false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &[true],
        "releasing only one lock source while GNOME ScreenSaver stays active MUST NOT unlock (`R1-H1`)"
    );
    MockScreenSaver::active_changed(gnome_ss.signal_emitter(), false)
        .await
        .unwrap();

    wait_until(Duration::from_secs(2), || {
        seen.lock().unwrap().as_slice() == [true, false]
    })
    .await;

    // Direct bitmask check: suspend (`Login1Sleep`) wake-from-sleep MUST NOT unlock while locked!
    let wake_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let wake_clone = Arc::clone(&wake_events);
    let bit_emitter = LockStateEmitter::new(
        Arc::new(move |ev| match ev {
            PlatformEvent::SessionLocked { .. } => wake_clone.lock().unwrap().push(true),
            PlatformEvent::SessionUnlocked { .. } => wake_clone.lock().unwrap().push(false),
            _ => {}
        }),
        Arc::new(|| SimInstant(20)),
        None,
    );
    bit_emitter.set_source_locked(LockSource::GnomeScreenSaver, true);
    bit_emitter.set_source_locked(LockSource::Login1Sleep, true);
    bit_emitter.set_source_locked(LockSource::Login1Sleep, false);
    assert!(bit_emitter.is_locked());
    assert_eq!(wake_events.lock().unwrap().as_slice(), &[true]);
    bit_emitter.set_source_locked(LockSource::GnomeScreenSaver, false);
    assert!(!bit_emitter.is_locked());
    assert_eq!(wake_events.lock().unwrap().as_slice(), &[true, false]);

    for t in tasks {
        t.abort();
    }
}

// #30. Simulate the synchronous GNOME refresh hook waiting on its shared
// state while the screen saver locks immediately after the machine wakes.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn wake_cannot_publish_a_stale_unlock_after_relock() {
    const CHILD: &str = "AEROGRID_LOCK_ORDER_CHILD";
    let limit = Duration::from_secs(5);
    if std::env::var_os(CHILD).is_none() {
        let bus = PrivateDbus::start().await;
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "wake_cannot_publish_a_stale_unlock_after_relock",
                "--nocapture",
            ])
            .env(CHILD, &bus.address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &bus.address)
            .kill_on_drop(true);
        let status = tokio::time::timeout(limit * 3, child.status())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success());
        return;
    }
    let private = std::env::var(CHILD).unwrap();
    assert!(private.starts_with("unix:path=") && private.ends_with("/session-bus.sock"));
    assert_eq!(std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap(), private);
    let session = PrivateDbus::start().await;
    let saver = session.connect().await;
    let login = zbus::Connection::system().await.unwrap();
    login.request_name("org.freedesktop.login1").await.unwrap();
    let (release, resume) = std::sync::mpsc::sync_channel(1);
    let resume = Mutex::new(resume);
    let entered = Arc::new(tokio::sync::Notify::new());
    let parked = Arc::clone(&entered);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let trace = Arc::clone(&seen);
    let emitter = LockStateEmitter::new(
        Arc::new(move |event| {
            trace
                .lock()
                .unwrap()
                .push(matches!(event, PlatformEvent::SessionLocked { .. }));
        }),
        Arc::new(|| SimInstant(20)),
        Some(Arc::new(move || {
            tokio::task::block_in_place(|| {
                parked.notify_one();
                resume.lock().unwrap().recv_timeout(limit * 2).unwrap();
            });
        })),
    );
    let tasks = spawn_lock_watchers(session.connect().await, emitter.clone(), true);
    subscribed_to(&login, "PrepareForSleep").await;
    subscribed_to(&saver, "org.freedesktop.ScreenSaver").await;
    for sleeping in [true, false] {
        login
            .emit_signal(
                None::<&str>,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                "PrepareForSleep",
                &(sleeping,),
            )
            .await
            .unwrap();
    }
    tokio::time::timeout(limit, entered.notified())
        .await
        .unwrap();
    saver
        .emit_signal(
            None::<&str>,
            "/ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "ActiveChanged",
            &(true,),
        )
        .await
        .unwrap();
    // If independently scheduled, force the competing delivery before
    // releasing the hook. One task can only process it after the hook.
    if tasks.len() > 1 {
        wait_until(limit, || seen.lock().unwrap().len() == 2).await;
    }
    release.send(()).unwrap();
    wait_until(limit, || seen.lock().unwrap().len() == 3).await;
    assert!(emitter.is_locked());
    assert_eq!(*seen.lock().unwrap(), [true, false, true]);
    for task in tasks {
        task.abort();
    }
}

async fn subscribed_to(conn: &zbus::Connection, source: &str) {
    let stats = Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus.Debug.Stats",
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rules: std::collections::HashMap<String, Vec<String>> =
                stats.call("GetAllMatchRules", &()).await.unwrap();
            if rules.values().flatten().any(|rule| rule.contains(source)) {
                break;
            }
        }
    })
    .await
    .unwrap();
}
