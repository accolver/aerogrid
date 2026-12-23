//! #49: supersede an unhide while native execution is blocked, not after convergence.
use super::delayed_publication::UnionCut;
use super::*;
use std::os::unix::process::ExitStatusExt;

const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug)]
enum Successor {
    Focus,
    Warp,
    Reverse,
    Destroy,
    Minimize,
    Disable,
}

#[tokio::test]
async fn focus_left() {
    exercise(Successor::Focus).await;
}

#[tokio::test]
async fn warp_pointer() {
    exercise(Successor::Warp).await;
}

#[tokio::test]
async fn reverse_switch() {
    exercise(Successor::Reverse).await;
}

#[tokio::test]
async fn destroy_incoming() {
    exercise(Successor::Destroy).await;
}

#[tokio::test]
async fn minimize_incoming() {
    exercise(Successor::Minimize).await;
}

#[tokio::test]
async fn client_minimize_crash() {
    minimize_crash(false).await;
}

#[tokio::test]
async fn rpc_minimize_crash() {
    minimize_crash(true).await;
}

fn normal(conn: &RustConnection, root: Window, atoms: &X11Atoms, name: &str) -> Window {
    create_test_window(
        conn,
        root,
        atoms,
        name,
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    )
}

fn defer_map(conn: &RustConnection, root: Window, atoms: &X11Atoms, win: Window) {
    // Force the original MapRequest through the worker's 4096-event scan
    // limit. Its deferred retry must not overtake the second minimize.
    assert!(conn.grab_server().is_ok_and(|c| c.check().is_ok()));
    assert!(conn.map_window(win).is_ok());
    let noise = ClientMessageEvent::new(
        32,
        win,
        atoms.WM_PROTOCOLS,
        ClientMessageData::from([0_u32; 5]),
    );
    for _ in 0..4097 {
        assert!(
            conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT, noise)
                .is_ok()
        );
    }
}

#[tokio::test]
async fn minimize_dock_reclassification_cannot_bypass_ownership() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = normal(&conn, root, &atoms, "Changing type");
    assert!(poll_until(TIMEOUT, || read_input_focus(&conn) == win).await);
    command(&sock, &["workspace", "2"]);
    let other = normal(&conn, root, &atoms, "Control");
    let hidden = || {
        observed_visibility(&conn, &atoms, win) == Some(false)
            && journal_matches_hidden(&wal, daemon.pid(), &[win])
            && read_input_focus(&conn) == other
    };
    assert!(poll_until(TIMEOUT, hidden).await);
    assert!(
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[atoms._NET_WM_WINDOW_TYPE_DOCK]
        )
        .is_ok()
    );
    assert!(conn.map_window(win).is_ok_and(|c| c.check().is_ok()));
    command(&sock, &["debug-windows"]);
    assert!(hidden());
    daemon.send_sigterm();
    assert!(poll_until(TIMEOUT, || daemon.try_wait().is_some_and(|s| s.success())).await);
}

#[tokio::test]
async fn minimize_quarantine_blocks_client_mutations() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = normal(&conn, root, &atoms, "Floating");
    assert!(poll_until(TIMEOUT, || read_input_focus(&conn) == win).await);
    command(&sock, &["layout", "floating"]);
    command(&sock, &["debug-windows"]);
    let sentinel = normal(&conn, root, &atoms, "Sentinel");
    assert!(poll_until(TIMEOUT, || read_input_focus(&conn) == sentinel).await);
    let before = read_geom(&conn, win);
    assert!(
        conn.delete_property(win, atoms._AEROGRID_WINDOW_LIFETIME)
            .is_ok()
    );
    send_root_client_message(
        &conn,
        root,
        win,
        atoms.WM_CHANGE_STATE,
        [WM_STATE_ICONIC, 0, 0, 0, 0],
    );
    assert!(
        conn.configure_window(win, &ConfigureWindowAux::new().x(77).width(777_u32))
            .is_ok()
    );
    request_fullscreen(&conn, root, win, &atoms);
    command(&sock, &["debug-windows"]);
    assert_eq!(read_geom(&conn, win), before);
    assert_not_fullscreen(&conn, win, &atoms);
    assert!(conn.destroy_window(win).is_ok_and(|c| c.check().is_ok()));
    assert!(poll_until(TIMEOUT, || managed(&conn, root, &atoms, &[sentinel])).await);
    daemon.send_sigterm();
    assert!(poll_until(TIMEOUT, || daemon.try_wait().is_some_and(|s| s.success())).await);
}

fn request_fullscreen(conn: &RustConnection, root: Window, win: Window, atoms: &X11Atoms) {
    send_root_client_message(
        conn,
        root,
        win,
        atoms._NET_WM_STATE,
        [1, atoms._NET_WM_STATE_FULLSCREEN, 0, 1, 0],
    );
}

fn assert_not_fullscreen(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    let reply = conn
        .get_property(false, win, atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 64)
        .unwrap_or_else(|e| panic!("{e}"))
        .reply()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        !reply
            .value32()
            .is_some_and(|mut flags| flags.any(|a| a == atoms._NET_WM_STATE_FULLSCREEN))
    );
}

#[tokio::test]
async fn withdrawn_deferred_initial_map_stays_unmapped() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = conn.generate_id().unwrap_or_else(|e| panic!("{e}"));
    assert!(
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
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
    defer_map(&conn, root, &atoms, win);
    let withdraw = UnmapNotifyEvent {
        response_type: x11rb::protocol::xproto::UNMAP_NOTIFY_EVENT,
        sequence: 0,
        event: root,
        window: win,
        from_configure: false,
    };
    assert!(
        conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT, withdraw)
            .is_ok()
    );
    assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
    let sentinel = normal(&conn, root, &atoms, "Sentinel");
    assert!(poll_until(TIMEOUT, || read_input_focus(&conn) == sentinel).await);
    command(&sock, &["debug-windows"]);
    assert_eq!(read_map_state(&conn, win), MapState::UNMAPPED);
    assert!(managed(&conn, root, &atoms, &[sentinel]));
    daemon.send_sigterm();
    assert!(poll_until(TIMEOUT, || daemon.try_wait().is_some_and(|s| s.success())).await);
}

#[tokio::test]
async fn minimize_repeat_fullscreen_and_disabled_remap() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = normal(&conn, root, &atoms, "Client");
    let focused = || {
        read_input_focus(&conn) == win && read_net_active_window(&conn, root, &atoms) == Some(win)
    };
    assert!(poll_until(TIMEOUT, focused).await);
    let marker = || read_cardinal_vec(&conn, win, atoms._AEROGRID_WINDOW_LIFETIME);
    let iconic = || observed_visibility(&conn, &atoms, win) == Some(false);
    for repeat in [false, true] {
        let old = marker();
        if repeat {
            defer_map(&conn, root, &atoms, win);
        }
        send_root_client_message(
            &conn,
            root,
            win,
            atoms.WM_CHANGE_STATE,
            [WM_STATE_ICONIC, 0, 0, 0, 0],
        );
        if repeat {
            assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
        }
        assert!(
            poll_until(TIMEOUT, || iconic()
                && marker().is_some()
                && marker() != old)
            .await
        );
    }
    let last = marker();
    let other = normal(&conn, root, &atoms, "Other");
    assert!(poll_until(TIMEOUT, || read_input_focus(&conn) == other).await);
    send_root_client_message(
        &conn,
        root,
        win,
        atoms._NET_WM_STATE,
        [1, atoms._NET_WM_STATE_FULLSCREEN, 0, 1, 0],
    );
    command(&sock, &["debug-windows"]);
    assert!(iconic());
    command(&sock, &["workspace", "2"]);
    assert!(
        poll_until(TIMEOUT, || observed_visibility(&conn, &atoms, other)
            == Some(false))
        .await
    );
    command(&sock, &["enable", "off"]);
    assert!(
        poll_until(TIMEOUT, || observed_visibility(&conn, &atoms, other)
            == Some(true))
        .await
    );
    // The disabled worker handles this request itself; the previous fullscreen
    // request must not have consumed the minimize or produced a new epoch.
    assert!(iconic());
    assert!(conn.map_window(win).is_ok_and(|c| c.check().is_ok()));
    assert!(
        poll_until(TIMEOUT, || focused()
            && observed_visibility(&conn, &atoms, win) == Some(true))
        .await
    );
    assert_eq!(marker(), last);
    assert!(conn.unmap_window(win).is_ok_and(|c| c.check().is_ok()));
    assert!(poll_until(TIMEOUT, || managed(&conn, root, &atoms, &[other])).await);
    assert!(conn.map_window(win).is_ok_and(|c| c.check().is_ok()));
    assert!(
        poll_until(TIMEOUT, || managed(&conn, root, &atoms, &[win, other])
            && marker().is_some()
            && marker() != last)
        .await
    );
    daemon.send_sigterm();
    assert!(poll_until(TIMEOUT, || daemon.try_wait().is_some_and(|s| s.success())).await);
}

// Make pruning impossible, then kill after native commit. Restart against
// the actual pre-minimize journal, including a sibling that MUST be restored.
async fn minimize_crash(rpc: bool) {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let state = tmp.path().join("state");
    let saved = tmp.path().join("saved");
    let wal = state.join("recovery.json");
    let cfg = write_test_config(tmp.path());
    let spawn = || spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    let mut daemon = spawn();
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let left = normal(&conn, root, &atoms, "Left");
    let right = normal(&conn, root, &atoms, "Right");
    assert!(
        poll_until(TIMEOUT, || split(&conn, left, right)
            && read_input_focus(&conn) == right)
        .await
    );
    let id = ipc_cmd(
        &sock,
        &["list-windows", "--focused", "--format", "%{window-id}"],
    );
    assert_eq!(id.exit_code, 0);
    command(&sock, &["workspace", "2"]);
    let hidden = |win| observed_visibility(&conn, &atoms, win) == Some(false);
    assert!(
        poll_until(TIMEOUT, || hidden(left)
            && hidden(right)
            && journal_matches_hidden(&wal, daemon.pid(), &[left, right]))
        .await
    );
    let marker = || read_cardinal_vec(&conn, right, atoms._AEROGRID_WINDOW_LIFETIME);
    let old = marker().unwrap_or_default();
    assert_eq!(old.len(), 4);
    assert!(std::fs::rename(&state, &saved).is_ok());
    assert!(std::fs::write(&state, b"block WAL").is_ok());
    if rpc {
        command(
            &sock,
            &["macos-native-minimize", "--window-id", id.stdout.trim()],
        );
    } else {
        send_root_client_message(
            &conn,
            root,
            right,
            atoms.WM_CHANGE_STATE,
            [WM_STATE_ICONIC, 0, 0, 0, 0],
        );
    }
    assert!(
        poll_until(TIMEOUT, || marker()
            .is_some_and(|m| m.len() == 4 && m != old && m != [0; 4]))
        .await
    );
    assert!(daemon.child.kill().is_ok());
    assert_eq!(daemon.child.wait().ok().and_then(|s| s.signal()), Some(9));
    assert!(hidden(left) && hidden(right));
    assert!(std::fs::remove_file(&state).is_ok());
    assert!(std::fs::rename(&saved, &state).is_ok());
    assert!(journal_matches_hidden(&wal, daemon.pid(), &[left, right]));
    let mut next = spawn();
    wait_for_socket(&sock).await;
    let focused = |win| {
        read_input_focus(&conn) == win && read_net_active_window(&conn, root, &atoms) == Some(win)
    };
    assert!(
        poll_until(TIMEOUT, || hidden(right)
            && observed_visibility(&conn, &atoms, left) == Some(true)
            && read_geom(&conn, left) == (0, 0, 1920, 1080)
            && focused(left)
            && matches!(wal.try_exists(), Ok(false)))
        .await
    );
    assert!(conn.map_window(right).is_ok_and(|c| c.check().is_ok()));
    assert!(
        poll_until(TIMEOUT, || split(&conn, left, right)
            && focused(right)
            && observed_visibility(&conn, &atoms, right) == Some(true))
        .await
    );
    next.send_sigterm();
    assert!(poll_until(TIMEOUT, || next.try_wait().is_some_and(|s| s.success())).await);
}

fn assert_pointer_available(conn: &RustConnection, root: Window) {
    use x11rb::protocol::xproto::{GrabMode, GrabStatus};
    // Check before releasing the initiating button, which would also
    // terminate an accidentally accepted drag.
    let grab = conn
        .grab_pointer(
            false,
            root,
            EventMask::POINTER_MOTION,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap_or_else(|e| panic!("{e}"))
        .reply()
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(grab.status, GrabStatus::SUCCESS);
}

fn drag_backend(
    display: &str,
) -> (
    aero_backend_linux_x11::X11StartResult,
    std::sync::mpsc::Receiver<aero_platform::PlatformEvent>,
) {
    use aero_backend_linux_x11::{X11Backend, X11Config};
    use aero_platform::PlatformEvent;
    let (tx, rx) = std::sync::mpsc::sync_channel(8);
    let start = X11Backend::connect_and_start(
        X11Config {
            display: Some(display.to_owned()),
            ..X11Config::default()
        },
        std::sync::Arc::new(move |event| {
            if matches!(
                event,
                PlatformEvent::UserDragStarted { .. }
                    | PlatformEvent::UserDragEnded { .. }
                    | PlatformEvent::BridgeDragCancelled { .. }
                    | PlatformEvent::X11Minimized { .. }
            ) {
                assert!(tx.try_send(event).is_ok());
            }
        }),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    (start, rx)
}

#[tokio::test]
async fn minimize_aborts_drag_even_on_marker_failure() {
    use aero_platform::{PlatformBackend, PlatformEvent, Point, Rect};
    use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT};
    for fail in [true, false] {
        let xvfb = XvfbSession::start(1920, 1080).await;
        let (conn, screen) =
            RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
        let root = conn.setup().roots[screen].root;
        let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
        let sibling = normal(&conn, root, &atoms, "Sibling");
        let win = normal(&conn, root, &atoms, "Dragging");
        assert_eq!(read_geom(&conn, win), (50, 50, 400, 300));
        let (start, rx) = drag_backend(&xvfb.display);
        let button = |event| {
            assert!(
                conn.xtest_fake_input(event, 2, 0, x11rb::NONE, 0, 0, 0)
                    .is_ok_and(|c| c.check().is_ok())
            );
        };
        let begin = |target| {
            inject_xtest_motion(&conn, root, 150, 150);
            button(BUTTON_PRESS_EVENT);
            send_root_client_message(
                &conn,
                root,
                target,
                atoms._NET_WM_MOVERESIZE,
                [150, 150, 8, 2, 1],
            );
            assert!(
                matches!(rx.recv_timeout(TIMEOUT), Ok(PlatformEvent::UserDragStarted { handle, .. }) if handle.0 == u64::from(target))
            );
        };
        begin(win);
        inject_xtest_motion(&conn, root, 750, 350);
        let moved = (650, 250, 400, 300);
        assert!(poll_until(TIMEOUT, || read_geom(&conn, win) == moved).await);
        if fail {
            assert!(
                conn.delete_property(win, atoms._AEROGRID_WINDOW_LIFETIME)
                    .is_ok_and(|c| c.check().is_ok())
            );
        }
        send_root_client_message(
            &conn,
            root,
            win,
            atoms.WM_CHANGE_STATE,
            [WM_STATE_ICONIC, 0, 0, 0, 0],
        );
        assert!(matches!(
            rx.recv_timeout(TIMEOUT),
            Ok(PlatformEvent::BridgeDragCancelled { .. })
        ));
        if !fail {
            assert!(
                matches!(rx.recv_timeout(TIMEOUT), Ok(PlatformEvent::X11Minimized { handle, .. }) if handle.0 == u64::from(win))
            );
        }
        start.backend.dispatch_warp_pointer(1, Point::new(512, 512));
        assert!(poll_until(TIMEOUT, || pointer(&conn, root) == Some((512, 512))).await);
        assert_pointer_available(&conn, root);
        button(BUTTON_RELEASE_EVENT);
        assert!(
            conn.ungrab_pointer(x11rb::CURRENT_TIME)
                .is_ok_and(|c| c.check().is_ok())
        );
        let expected_map = if fail {
            MapState::VIEWABLE
        } else {
            MapState::UNMAPPED
        };
        assert_eq!(read_map_state(&conn, win), expected_map);
        // Queue a real mutation before the sibling's drag request on the
        // same connection. Neither quarantine nor minimization permits it.
        request_fullscreen(&conn, root, win, &atoms);
        // A cancelled grab must neither swallow the next drag nor keep
        // suppressing layout writes. Never revive the failed adoption.
        begin(sibling);
        inject_xtest_motion(&conn, root, 250, 230);
        assert!(
            poll_until(TIMEOUT, || read_geom(&conn, sibling)
                == (150, 130, 400, 300))
            .await
        );
        button(BUTTON_RELEASE_EVENT);
        assert!(matches!(
            rx.recv_timeout(TIMEOUT),
            Ok(PlatformEvent::UserDragEnded { handle, final_rect, .. })
                if handle.0 == u64::from(sibling) && final_rect == Rect::new(150, 130, 400, 300)
        ));
        reconcile_sibling(&conn, sibling, &start).await;
        assert_eq!(read_geom(&conn, win), moved);
        assert_eq!(read_map_state(&conn, win), expected_map);
        assert_not_fullscreen(&conn, win, &atoms);
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        let _ = start.backend.shutdown_and_join(TIMEOUT);
    }
}

async fn reconcile_sibling(
    conn: &RustConnection,
    sibling: Window,
    start: &aero_backend_linux_x11::X11StartResult,
) {
    use aero_platform::{PlatformBackend, Rect, WindowShowMoveOp};
    let (handle, mark) = identity(start, sibling);
    start.backend.dispatch_show_with_lifetimes(
        2,
        vec![WindowShowMoveOp {
            handle,
            tx_gen: 2,
            topology_epoch: 1,
            unhide: false,
            target_rect: Rect::new(0, 0, 960, 1080),
            is_floating: false,
            is_native_fullscreen: false,
            cross_dpi_move: false,
        }],
        vec![(handle, mark)],
    );
    assert!(poll_until(TIMEOUT, || read_geom(conn, sibling) == (0, 0, 960, 1080)).await);
}

fn identity(
    start: &aero_backend_linux_x11::X11StartResult,
    win: Window,
) -> (aero_platform::PlatformWindowHandle, [u32; 4]) {
    start
        .adopted_windows
        .iter()
        .find(|(info, _)| info.handle.0 == u64::from(win))
        .map_or_else(
            || panic!("not adopted: {win}"),
            |(info, mark)| (info.handle, *mark),
        )
}

#[tokio::test]
async fn rejected_click_and_drag_release_pointer() {
    use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT};
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let left = normal(&conn, root, &atoms, "Left");
    let right = normal(&conn, root, &atoms, "Right");
    assert!(
        poll_until(TIMEOUT, || split(&conn, left, right)
            && read_input_focus(&conn) == right)
        .await
    );
    let property = atoms._AEROGRID_WINDOW_LIFETIME;
    let mark = read_cardinal_vec(&conn, left, property).unwrap_or_default();
    assert_eq!(mark.len(), 4);
    assert!(
        conn.delete_property(left, property)
            .is_ok_and(|c| c.check().is_ok())
    );
    inject_xtest_click(&conn, root, 200, 300);
    let button = |event| {
        assert!(
            conn.xtest_fake_input(event, 2, 0, x11rb::NONE, 0, 0, 0)
                .is_ok_and(|c| c.check().is_ok())
        );
    };
    button(BUTTON_PRESS_EVENT);
    send_root_client_message(
        &conn,
        root,
        left,
        atoms._NET_WM_MOVERESIZE,
        [200, 300, 8, 2, 1],
    );
    assert_eq!(read_input_focus(&conn), right);
    command(&sock, &["debug-windows"]);
    assert_pointer_available(&conn, root);
    button(BUTTON_RELEASE_EVENT);
    assert!(
        conn.ungrab_pointer(x11rb::CURRENT_TIME)
            .is_ok_and(|c| c.check().is_ok())
    );
    assert_eq!(read_input_focus(&conn), right);
    assert_eq!(read_net_active_window(&conn, root, &atoms), Some(right));
    assert!(
        conn.change_property32(PropMode::REPLACE, left, property, AtomEnum::CARDINAL, &mark)
            .is_ok_and(|c| c.check().is_ok())
    );
    inject_xtest_click(&conn, root, 200, 300);
    assert!(poll_until(TIMEOUT, || read_input_focus(&conn) == left).await);
    daemon.send_sigterm();
    assert!(poll_until(TIMEOUT, || daemon.try_wait().is_some_and(|s| s.success())).await);
}

fn wm_check_window(conn: &RustConnection, root: Window, atoms: &X11Atoms) -> Window {
    conn.get_property(
        false,
        root,
        atoms._NET_SUPPORTING_WM_CHECK,
        AtomEnum::WINDOW,
        0,
        1,
    )
    .ok()
    .and_then(|c| c.reply().ok())
    .and_then(|r| r.value32()?.next())
    .unwrap_or_else(|| panic!("missing WM check window"))
}

#[tokio::test]
async fn rejected_focus_parks_before_hide() {
    use aero_backend_linux_x11::{X11Backend, X11Config};
    use aero_platform::{
        ApplyOutcome, FocusOp, HideMethod, PlatformBackend, PlatformEvent, Point, Rect,
        WindowHideOp,
    };
    let xvfb = XvfbSession::start(1920, 1080).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let outgoing = normal(&conn, root, &atoms, "Outgoing");
    let incoming = normal(&conn, root, &atoms, "Incoming");
    let (tx, rx) = std::sync::mpsc::sync_channel(4);
    let start = X11Backend::connect_and_start(
        X11Config {
            display: Some(xvfb.display.clone()),
            ..X11Config::default()
        },
        std::sync::Arc::new(move |event| {
            if let PlatformEvent::ApplyOutcome {
                outcome: ApplyOutcome::FocusApplied { focus_gen, target },
                ..
            } = event
            {
                assert!(tx.try_send((focus_gen, target)).is_ok());
            }
        }),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let (old, old_mark) = identity(&start, outgoing);
    let (new, new_mark) = identity(&start, incoming);
    let park = wm_check_window(&conn, root, &atoms);
    let focus = |target, focus_gen| {
        Some(FocusOp {
            target: Some(target),
            focus_gen,
            raise: true,
        })
    };
    start
        .backend
        .dispatch_hide_with_focus_lifetime(1, vec![], focus(old, 1), Some(old_mark));
    assert_eq!(rx.recv_timeout(TIMEOUT).ok(), Some((1, Some(old))));
    assert!(poll_until(TIMEOUT, || read_input_focus(&conn) == outgoing).await);
    assert_ne!(old_mark, new_mark);
    assert!(
        conn.change_property32(
            PropMode::REPLACE,
            incoming,
            atoms._AEROGRID_WINDOW_LIFETIME,
            AtomEnum::CARDINAL,
            &old_mark
        )
        .is_ok_and(|c| c.check().is_ok())
    );
    start
        .backend
        .dispatch_hide_with_focus_lifetime(2, vec![], focus(new, 2), Some(new_mark));
    start.backend.dispatch_warp_pointer(2, Point::new(129, 452));
    assert!(poll_until(TIMEOUT, || pointer(&conn, root) == Some((129, 452))).await);
    assert_eq!(read_input_focus(&conn), outgoing);
    assert_eq!(read_net_active_window(&conn, root, &atoms), Some(outgoing));
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    // create_test_window already selects StructureNotify on outgoing.
    // Observe both events on one connection so server order is preserved.
    let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
        .event_mask(EventMask::FOCUS_CHANGE);
    assert!(
        conn.change_window_attributes(park, &attrs)
            .is_ok_and(|c| c.check().is_ok())
    );
    start.backend.dispatch_hide_with_focus_lifetime(
        3,
        vec![WindowHideOp {
            handle: old,
            tx_gen: 3,
            topology_epoch: 1,
            method: HideMethod::X11UnmapMarked(old_mark),
            park_position: None,
            corner_attempt: None,
            resize_park: None,
            restore_rect: Rect::new(50, 50, 400, 300),
        }],
        focus(new, 3),
        Some(new_mark),
    );
    start.backend.dispatch_warp_pointer(3, Point::new(123, 456));
    assert!(poll_until(TIMEOUT, || pointer(&conn, root) == Some((123, 456))).await);
    assert_eq!(observed_visibility(&conn, &atoms, outgoing), Some(false));
    // The synchronous visibility query fences delivery of the unmap.
    assert_park_before_unmap(&conn, park, outgoing);
    let receipt = rx.try_recv().ok();
    assert_eq!((read_input_focus(&conn), receipt), (park, None));
    assert_eq!(
        read_net_active_window(&conn, root, &atoms),
        Some(x11rb::NONE)
    );
    let _ = start.backend.shutdown_and_join(TIMEOUT);
}

fn assert_park_before_unmap(conn: &RustConnection, park: Window, outgoing: Window) {
    let mut notifications = Vec::new();
    while let Some(event) = conn.poll_for_event().unwrap_or_else(|e| panic!("{e}")) {
        match event {
            Event::FocusIn(e) if e.event == park && e.response_type & 0x80 == 0 => {
                notifications.push("park");
            }
            Event::UnmapNotify(e) if e.window == outgoing && e.response_type & 0x80 == 0 => {
                notifications.push("unmap");
            }
            _ => {}
        }
    }
    assert_eq!(notifications, ["park", "unmap"]);
}

// Deliver a real Stage A batch only after the worker has committed the client's
// minimize. The sibling's configure fences the stale operation without sleeps.
#[tokio::test]
async fn minimize_before_stale_batch() {
    use aero_backend_linux_x11::{X11Backend, X11Config};
    use aero_platform::{
        FocusOp, HideMethod, PlatformBackend, Point, Rect, WindowHideOp, WindowShowMoveOp,
    };
    let xvfb = XvfbSession::start(1920, 1080).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let right = normal(&conn, root, &atoms, "Right");
    let left = normal(&conn, root, &atoms, "Left");
    assert_eq!(read_geom(&conn, left), (50, 50, 400, 300));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let start = X11Backend::connect_and_start(
        X11Config {
            display: Some(xvfb.display.clone()),
            ..X11Config::default()
        },
        std::sync::Arc::new(move |event| {
            use aero_platform::{ApplyOutcome, PlatformEvent};
            if matches!(
                event,
                PlatformEvent::ApplyOutcome {
                    outcome: ApplyOutcome::Hidden { .. } | ApplyOutcome::FocusApplied { .. },
                    ..
                }
            ) {
                let _ = tx.try_send(event);
            }
        }),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let mut ops = Vec::new();
    let mut lifetimes = Vec::new();
    for win in [right, left] {
        let (info, lifetime) = start
            .adopted_windows
            .iter()
            .find(|(info, _)| info.handle.0 == u64::from(win))
            .unwrap_or_else(|| panic!("missing {win}"));
        lifetimes.push((info.handle, *lifetime));
        ops.push(WindowShowMoveOp {
            handle: info.handle,
            tx_gen: 2,
            topology_epoch: 1,
            unhide: true,
            target_rect: Rect::new(0, 0, 1920, 1080),
            is_floating: false,
            is_native_fullscreen: false,
            cross_dpi_move: false,
        });
    }
    send_root_client_message(
        &conn,
        root,
        right,
        atoms.WM_CHANGE_STATE,
        [WM_STATE_ICONIC, 0, 0, 0, 0],
    );
    let iconic = || observed_visibility(&conn, &atoms, right) == Some(false);
    assert!(poll_until(TIMEOUT, iconic).await);
    let (handle, old) = lifetimes[0];
    start
        .backend
        .dispatch_show_with_lifetimes(2, ops, lifetimes);
    assert!(poll_until(TIMEOUT, || read_geom(&conn, left) == (0, 0, 1920, 1080)).await);
    assert!(iconic(), "stale Stage A resurrected the minimized client");
    assert_eq!(read_geom(&conn, right), (50, 50, 400, 300));
    start.backend.dispatch_hide_with_focus_lifetime(
        2,
        vec![WindowHideOp {
            handle,
            tx_gen: 2,
            topology_epoch: 1,
            method: HideMethod::X11UnmapMarked(old),
            park_position: None,
            corner_attempt: None,
            resize_park: None,
            restore_rect: Rect::new(50, 50, 400, 300),
        }],
        Some(FocusOp {
            target: Some(handle),
            focus_gen: 2,
            raise: true,
        }),
        Some(old),
    );
    start.backend.dispatch_warp_pointer(2, Point::new(123, 456));
    assert!(poll_until(TIMEOUT, || pointer(&conn, root) == Some((123, 456))).await);
    assert!(iconic());
    assert_ne!(read_input_focus(&conn), right);
    assert!(matches!(
        rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    let _ = start.backend.shutdown_and_join(TIMEOUT);
}

#[tokio::test]
async fn disable() {
    exercise(Successor::Disable).await;
}

fn pointer(conn: &RustConnection, root: Window) -> Option<(i16, i16)> {
    let reply = conn.query_pointer(root).ok()?.reply().ok()?;
    Some((reply.root_x, reply.root_y))
}

fn command(sock: &Path, args: &[&str]) {
    let result = ipc_cmd(sock, args);
    assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
}

fn split(conn: &RustConnection, left: Window, right: Window) -> bool {
    read_geom(conn, left) == (0, 0, 960, 1080) && read_geom(conn, right) == (960, 0, 960, 1080)
}

async fn stage(
    (next, delay): (Successor, Option<&Path>),
    conn: &RustConnection,
    root: Window,
    atoms: &X11Atoms,
    sock: &Path,
    wal: &Path,
    journal: impl Fn(&[Window]) -> bool,
) -> ([Window; 3], Option<UnionCut>) {
    let create = |name| {
        create_test_window(
            conn,
            root,
            atoms,
            name,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    };
    let command = |args: &[&str]| command(sock, args);
    let visible = |win| observed_visibility(conn, atoms, win) == Some(true);
    let hidden = |win| observed_visibility(conn, atoms, win) == Some(false);
    let focused = |win| {
        read_input_focus(conn) == win && read_net_active_window(conn, root, atoms) == Some(win)
    };
    let left = create("Left");
    let right = create("Right");
    assert!(poll_until(TIMEOUT, || split(conn, left, right) && focused(right)).await);
    command(&["workspace", "2"]);
    assert!(
        poll_until(TIMEOUT, || hidden(left)
            && hidden(right)
            && journal(&[left, right]))
        .await,
        "{next:?} initial hide: left={:?} right={:?} journal={:?} traces={:?}",
        observed_visibility(conn, atoms, left),
        observed_visibility(conn, atoms, right),
        aero_daemon::wal::read_and_verify_wal(wal),
        ["Left", "Right"].map(|title| hide_trace(sock, title))
    );
    let control = create("Control");
    assert!(
        poll_until(TIMEOUT, || visible(control)
            && read_geom(conn, control) == (0, 0, 1920, 1080)
            && focused(control))
        .await
    );
    inject_xtest_motion(conn, root, 100, 100);
    assert_eq!(pointer(conn, root), Some((100, 100)));

    // A checked server grab fences the WM's X connection, but not IPC or the WAL writer.
    // The three-entry journal proves the first switch reached the coordinator.
    assert!(conn.grab_server().is_ok_and(|c| c.check().is_ok()));
    let mut cut = delay.map(UnionCut::arm);
    command(&["workspace", "1"]);
    let staged = || journal(&[left, right, control]);
    if !poll_until(TIMEOUT, staged).await {
        // Debug RPCs need the WM's X connection. Release the grab on failure only.
        assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
        panic!(
            "{next:?} staging: journal={:?} traces={:?}",
            aero_daemon::wal::read_and_verify_wal(wal),
            ["Left", "Right", "Control"].map(|title| hide_trace(sock, title))
        );
    }
    if let Some(gate) = &mut cut {
        assert!(hidden(left) && hidden(right) && visible(control) && staged());
        gate.capture(conn, atoms, wal);
        drain_switch_events(conn);
        assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
        gate.await_writer_fence(sock).await;
    }
    match next {
        Successor::Focus => command(&["focus", "left"]),
        Successor::Warp => command(&["move-mouse", "monitor-force-center"]),
        Successor::Reverse => command(&["workspace", "2"]),
        Successor::Destroy => assert!(conn.destroy_window(right).is_ok_and(|c| c.check().is_ok())),
        // Race a real client request; either worker ordering must converge to minimized.
        Successor::Minimize => send_root_client_message(
            conn,
            root,
            right,
            atoms.WM_CHANGE_STATE,
            [WM_STATE_ICONIC, 0, 0, 0, 0],
        ),
        Successor::Disable => command(&["enable", "off"]),
    }
    if let Some(gate) = &cut {
        gate.release(sock, conn, atoms, control).await;
    } else {
        assert!(hidden(left) && visible(control) && staged());
        assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
    }
    ([left, right, control], cut)
}

fn managed(conn: &RustConnection, root: Window, atoms: &X11Atoms, expected: &[Window]) -> bool {
    let Ok(cookie) = conn.get_property(false, root, atoms._NET_CLIENT_LIST, AtomEnum::WINDOW, 0, 4)
    else {
        return false;
    };
    cookie.reply().is_ok_and(|reply| {
        reply.bytes_after == 0
            && reply.value32().is_some_and(|values| {
                let windows: Vec<_> = values.collect();
                windows.len() == expected.len() && expected.iter().all(|w| windows.contains(w))
            })
    })
}

async fn exercise(next: Successor) {
    run_reversal(next, false).await;
    if matches!(next, Successor::Warp | Successor::Minimize) {
        run_reversal(next, true).await;
    }
}

async fn run_reversal(next: Successor, delayed: bool) {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let mut daemon = if delayed {
        delayed_publication::start(tmp.path(), &xvfb.display, &sock, &wal)
    } else {
        let cfg = write_test_config(tmp.path());
        spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[])
    };
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let journal = |hidden: &[Window]| journal_matches_hidden(&wal, daemon.pid(), hidden);
    let scenario = (next, delayed.then_some(tmp.path()));
    let ([left, right, control], cut) =
        stage(scenario, &conn, root, &atoms, &sock, &wal, journal).await;
    let visible = |win| observed_visibility(&conn, &atoms, win) == Some(true);
    let hidden = |win| observed_visibility(&conn, &atoms, win) == Some(false);
    let focused = |win| {
        read_input_focus(&conn) == win && read_net_active_window(&conn, root, &atoms) == Some(win)
    };
    let full = |win| read_geom(&conn, win) == (0, 0, 1920, 1080);
    let split = || split(&conn, left, right);
    let pointer = || pointer(&conn, root);
    let switched = || hidden(control) && journal(&[control]) && visible(left);
    let settled = || match next {
        Successor::Reverse => {
            hidden(left)
                && hidden(right)
                && visible(control)
                && full(control)
                && focused(control)
                && journal(&[left, right])
        }
        Successor::Disable => visible(left) && visible(right) && visible(control) && journal(&[]),
        Successor::Destroy => switched() && full(left) && focused(left),
        Successor::Minimize => switched() && hidden(right) && full(left) && focused(left),
        Successor::Focus => switched() && visible(right) && split() && focused(left),
        Successor::Warp => {
            switched()
                && visible(right)
                && split()
                && focused(right)
                && pointer() == Some((960, 540))
        }
    };
    assert!(
        poll_until(cut.as_ref().map_or(TIMEOUT, UnionCut::remaining), || {
            settled()
                && cut.as_ref().is_none_or(|gate| {
                    gate.authorized(&sock, &wal, &conn, &atoms, daemon.pid(), control)
                })
        })
        .await,
        "{next:?}: left={:?}, right={:?}, control={:?}, focus={}, wal={:?}, traces={:?}",
        observed_visibility(&conn, &atoms, left),
        observed_visibility(&conn, &atoms, right),
        observed_visibility(&conn, &atoms, control),
        read_input_focus(&conn),
        aero_daemon::wal::read_and_verify_wal(&wal),
        ["Left", "Right", "Control"].map(|title| hide_trace(&sock, title))
    );
    // `list-windows --all` filters by monitor, excluding workspace-less minimized
    // windows. Check the WM's native client list to rule out an orphaned iconic XID.
    let expected: &[Window] = if matches!(next, Successor::Destroy) {
        &[left, control]
    } else {
        &[left, right, control]
    };
    assert!(
        poll_until(TIMEOUT, || managed(&conn, root, &atoms, expected)
            && settled())
        .await
    );
    if matches!(next, Successor::Reverse) {
        // Require new native progress even if the initial switch never got to map a tile.
        command(&sock, &["move-mouse", "monitor-force-center"]);
        assert!(poll_until(TIMEOUT, || pointer() == Some((960, 540)) && settled()).await);
    }
    assert!(daemon.child.kill().is_ok());
    assert_eq!(daemon.child.wait().ok().and_then(|s| s.signal()), Some(9));
    assert!(
        poll_until(Duration::from_secs(4), || {
            matches!(wal.try_exists(), Ok(false))
                && visible(control)
                && full(control)
                && visible(left)
                && match next {
                    Successor::Destroy => full(left),
                    Successor::Minimize => full(left) && hidden(right),
                    _ => visible(right) && split(),
                }
        })
        .await
    );
}
