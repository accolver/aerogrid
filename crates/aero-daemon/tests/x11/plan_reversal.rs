//! #49: supersede an unhide while native execution is blocked, not after convergence.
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
    next: Successor,
    conn: &RustConnection,
    root: Window,
    atoms: &X11Atoms,
    sock: &Path,
    journal: impl Fn(&[Window]) -> bool,
) -> [Window; 3] {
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
        .await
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
    command(&["workspace", "1"]);
    let staged = || journal(&[left, right, control]);
    assert!(poll_until(TIMEOUT, staged).await);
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
    assert!(hidden(left) && visible(control) && staged());
    assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
    [left, right, control]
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
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let mut daemon = spawn_aerospaced(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let journal = |hidden: &[Window]| journal_matches_hidden(&wal, daemon.pid(), hidden);
    let [left, right, control] = stage(next, &conn, root, &atoms, &sock, journal).await;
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
        poll_until(TIMEOUT, settled).await,
        "{next:?}: left={:?}, right={:?}, control={:?}, focus={}, wal={:?}",
        observed_visibility(&conn, &atoms, left),
        observed_visibility(&conn, &atoms, right),
        observed_visibility(&conn, &atoms, control),
        read_input_focus(&conn),
        aero_daemon::wal::read_and_verify_wal(&wal)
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
