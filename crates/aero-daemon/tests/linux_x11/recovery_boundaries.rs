//! Real server faults and SIGKILL boundaries for #35 and #46.

use super::*;
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;
use x11rb::protocol::xproto::{
    CHANGE_PROPERTY_REQUEST, GET_ATOM_NAME_REQUEST, GET_PROPERTY_REQUEST,
    GET_WINDOW_ATTRIBUTES_REQUEST, MAP_WINDOW_REQUEST,
};

const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    RejectWrite,
    RejectReadback,
    Adoption,
    Shutdown,
    Topology(u32),
    Redirect,
    BeforeGrab,
}

// Inspect a single connection. In crash tests, leave startup replay and
// subsequent watchdog connections transparent.
struct Relay {
    display: String,
    path: PathBuf,
    task: tokio::task::JoinHandle<io::Result<()>>,
    hit: oneshot::Receiver<()>,
    disconnect: Option<oneshot::Sender<()>>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Relay {
    fn start(x: &XvfbSession, target: Window, marker: u32, fault: Fault) -> Self {
        // x11rb's unix/:N transport uses this exact pathname. Bind exclusively;
        // never unlink an existing display or listen on a network interface.
        let (listener, path, display) = (40000..50000)
            .find_map(|n| {
                let path = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
                UnixListener::bind(&path)
                    .ok()
                    .map(|l| (l, path, format!("unix/:{n}")))
            })
            .unwrap_or_else(|| panic!("no free X11 relay socket"));
        let upstream = format!("/tmp/.X11-unix/X{}", &x.display[1..]);
        let (signal, hit) = oneshot::channel();
        let (disconnect, release) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut gate = Some((signal, release));
            let mut replay = fault == Fault::Adoption;
            loop {
                let (mut client, _) = listener.accept().await?;
                if client.peer_cred()?.uid() != rustix::process::getuid().as_raw() {
                    continue;
                }
                let mut server = UnixStream::connect(&upstream).await?;
                let connection_gate = if std::mem::take(&mut replay) {
                    None
                } else {
                    gate.take()
                };
                if let Some((signal, release)) = connection_gate {
                    let (mut input, mut output) = client.split();
                    let (mut replies, mut requests) = server.split();
                    tokio::select! {
                        _ = tokio::io::copy(&mut replies, &mut output) => {},
                        _ = intercept(&mut input, &mut requests, target, marker, fault, signal, release) => {},
                    }
                } else {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            }
        });
        Self {
            display,
            path,
            task,
            hit,
            disconnect: Some(disconnect),
        }
    }

    async fn reached(&mut self) {
        assert_eq!(tokio::time::timeout(LIMIT, &mut self.hit).await, Ok(Ok(())));
    }

    fn kill(&mut self, daemon: &mut ChildGuard) {
        use std::os::unix::process::ExitStatusExt;
        daemon.kill_sigkill();
        assert_eq!(daemon.try_wait().and_then(|s| s.signal()), Some(9));
        // Drop both relay halves to release any X server grab before probing X.
        self.release();
    }

    fn release(&mut self) {
        assert!(self.disconnect.take().is_some_and(|tx| tx.send(()).is_ok()));
    }
}

// Forward the native-endian x11rb setup and ordinary requests. After the
// selected request, resume byte copying or hold until the daemon is dead.
async fn intercept(
    client: &mut tokio::net::unix::ReadHalf<'_>,
    server: &mut tokio::net::unix::WriteHalf<'_>,
    target: Window,
    marker: u32,
    fault: Fault,
    signal: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
) -> io::Result<()> {
    let mut setup = [0; 12];
    client.read_exact(&mut setup).await?;
    assert_eq!(
        setup[0],
        if cfg!(target_endian = "little") {
            b'l'
        } else {
            b'B'
        }
    );
    server.write_all(&setup).await?;
    let padded = |a, b| usize::from(u16::from_ne_bytes([a, b])).next_multiple_of(4);
    let mut body = vec![0; padded(setup[6], setup[7]) + padded(setup[8], setup[9])];
    client.read_exact(&mut body).await?;
    server.write_all(&body).await?;
    let mut marker_sent = false;
    let mut queried_root = false;
    loop {
        let mut head = [0; 4];
        client.read_exact(&mut head).await?;
        let words = u16::from_ne_bytes([head[2], head[3]]);
        assert_ne!(words, 0, "unexpected BIG-REQUESTS frame");
        body.resize(usize::from(words) * 4 - 4, 0);
        client.read_exact(&mut body).await?;
        let window = body.starts_with(&target.to_ne_bytes());
        let property = window && body.get(4..8) == Some(&marker.to_ne_bytes());
        let write = property && head[0] == CHANGE_PROPERTY_REQUEST;
        let readback = property && marker_sent && head[0] == GET_PROPERTY_REQUEST;
        marker_sent |= write;
        let selected = match fault {
            Fault::RejectWrite => write,
            Fault::RejectReadback | Fault::Adoption => readback,
            Fault::Shutdown => window && head[0] == MAP_WINDOW_REQUEST,
            Fault::Topology(left) => head[0] == GET_ATOM_NAME_REQUEST && body == left.to_ne_bytes(),
            Fault::BeforeGrab => head[0] == x11rb::protocol::xproto::GRAB_SERVER_REQUEST,
            Fault::Redirect => {
                window
                    && head[0] == GET_WINDOW_ATTRIBUTES_REQUEST
                    && std::mem::replace(&mut queried_root, true)
            }
        };
        if !selected {
            server.write_all(&head).await?;
            server.write_all(&body).await?;
            continue;
        }
        if matches!(fault, Fault::RejectWrite | Fault::RejectReadback) {
            // NONE is invalid as the property atom. Xvfb generates BadAtom
            // at the real sequence number; no reply or error is synthesized.
            body[4..8].fill(0);
            server.write_all(&head).await?;
            server.write_all(&body).await?;
            let _ = signal.send(());
            tokio::io::copy(client, server).await?;
        } else if matches!(fault, Fault::Redirect | Fault::BeforeGrab) {
            // The first root attributes reply has already been consumed.
            let _ = signal.send(());
            let _ = tokio::time::timeout(LIMIT, release).await;
            server.write_all(&head).await?;
            server.write_all(&body).await?;
            tokio::io::copy(client, server).await?;
        } else {
            let _ = signal.send(());
            let _ = tokio::time::timeout(LIMIT, release).await;
        }
        return Ok(());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchdog_waits_for_redirect_release_or_retains_wal() {
    let f = Fixture::new().await;
    let tile = f.window("Original");
    let mut first = f.start(&f.x.display, &["--no-watchdog"]);
    let token = f.hide(&first, tile).await;
    first.kill_sigkill();
    f.wait_for_redirect_release().await;
    let control = f.window("Control");
    let set_mask = |mask| {
        let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
        assert!(
            f.conn
                .change_window_attributes(f.root, &attrs)
                .is_ok_and(|c| c.check().is_ok())
        );
    };
    // Run a real watchdog with immediate pipe EOF. No selection owner: only
    // the root's combined event mask reveals the surviving redirect.
    let watchdog = |display: &str| ChildGuard {
        child: Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"))
            .args(["--watchdog", "--display", display, "--socket"])
            .arg(&f.sock)
            .arg("--wal-path")
            .arg(&f.wal)
            .stdin(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("{e}")),
    };
    // A new redirect acquired after preflight must also prevent mutation.
    let mut late = Relay::start(&f.x, f.root, 0, Fault::BeforeGrab);
    let mut raced = watchdog(&late.display);
    late.reached().await;
    set_mask(EventMask::SUBSTRUCTURE_REDIRECT);
    late.release();
    assert!(poll_until(LIMIT, || raced.try_wait().is_some()).await);
    assert_eq!(raced.try_wait().and_then(|s| s.code()), Some(2));
    assert!(journal_matches_hidden(&f.wal, first.pid(), &[tile]));
    assert_eq!(observed_visibility(&f.conn, &f.atoms, tile), Some(false));
    f.check_control(control);

    let mut blocked = watchdog(&f.x.display);
    assert!(poll_until(LIMIT, || blocked.try_wait().is_some()).await);
    assert_eq!(blocked.try_wait().and_then(|s| s.code()), Some(2));
    assert!(journal_matches_hidden(&f.wal, first.pid(), &[tile]));
    assert_eq!(observed_visibility(&f.conn, &f.atoms, tile), Some(false));
    f.check_control(control);
    let mut relay = Relay::start(&f.x, f.root, 0, Fault::Redirect);
    let mut retry = watchdog(&relay.display);
    relay.reached().await;
    set_mask(EventMask::NO_EVENT);
    relay.release();
    assert!(poll_until(LIMIT, || retry.try_wait().is_some()).await);
    assert!(retry.try_wait().is_some_and(|s| s.success()));
    assert!(!f.wal.exists());
    assert_eq!(observed_visibility(&f.conn, &f.atoms, tile), Some(true));
    assert_eq!(f.token(tile), Some(token));
    f.check_control(control);
}

struct Fixture {
    x: XvfbSession,
    conn: RustConnection,
    root: Window,
    atoms: X11Atoms,
    sock: PathBuf,
    wal: PathBuf,
    cfg: PathBuf,
    _tmp: tempfile::TempDir,
}

impl Fixture {
    async fn wait_for_redirect_release(&self) {
        assert!(
            poll_until(LIMIT, || self
                .conn
                .get_window_attributes(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|attrs| !attrs
                    .all_event_masks
                    .contains(EventMask::SUBSTRUCTURE_REDIRECT)))
            .await
        );
    }

    async fn new() -> Self {
        let x = XvfbSession::start(3840, 1080).await;
        let (conn, screen) =
            RustConnection::connect(Some(&x.display)).unwrap_or_else(|e| panic!("{e}"));
        let root = conn.setup().roots[screen].root;
        let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        Self {
            x,
            conn,
            root,
            atoms,
            sock: tmp.path().join("run/s.sock"),
            wal: tmp.path().join("state/recovery.json"),
            cfg: write_test_config(tmp.path()),
            _tmp: tmp,
        }
    }

    fn window(&self, name: &str) -> Window {
        let win = create_test_window(
            &self.conn,
            self.root,
            &self.atoms,
            name,
            self.atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        );
        let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
            .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE);
        assert!(
            self.conn
                .change_window_attributes(win, &attrs)
                .is_ok_and(|c| c.check().is_ok())
        );
        win
    }

    fn start(&self, display: &str, args: &[&str]) -> ChildGuard {
        spawn_aerogrid_daemon(display, &self.sock, &self.wal, &self.cfg, args)
    }

    fn token(&self, win: Window) -> Option<Vec<u32>> {
        read_cardinal_vec(&self.conn, win, self.atoms._AEROGRID_WINDOW_LIFETIME)
    }

    async fn hide(&self, daemon: &ChildGuard, tile: Window) -> Vec<u32> {
        wait_for_socket(&self.sock).await;
        assert!(poll_until(LIMIT, || read_geom(&self.conn, tile) == (0, 0, 3840, 1080)).await);
        let token = self.token(tile).unwrap_or_default();
        assert_eq!(token.len(), 4);
        assert_eq!(ipc_cmd(&self.sock, &["workspace", "2"]).exit_code, 0);
        assert!(
            poll_until(LIMIT, || observed_visibility(&self.conn, &self.atoms, tile)
                == Some(false)
                && journal_matches_hidden(&self.wal, daemon.pid(), &[tile]))
            .await
        );
        let Ok(Some(doc)) = aero_daemon::wal::read_and_verify_wal(&self.wal) else {
            panic!("missing WAL")
        };
        assert!(
            matches!(doc.payload.entries[0].hide_method, aero_platform::HideMethod::X11UnmapMarked(t) if t.as_slice() == token)
        );
        token
    }

    fn check_control(&self, win: Window) {
        assert_eq!(read_map_state(&self.conn, win), MapState::VIEWABLE);
        let frame = (50, 50, 400, 300);
        assert_eq!(read_geom(&self.conn, win), frame);
        assert_eq!(read_wm_state_code(&self.conn, &self.atoms, win), None);
        assert_controls_untouched(&self.conn, &self.atoms, &[(win, frame)]);
    }

    async fn restart(&self, name: &str) {
        let mut next = self.start(&self.x.display, &[]);
        wait_for_socket(&self.sock).await;
        assert!(
            poll_until(LIMIT, || ipc_cmd(&self.sock, &["list-windows", "--all"])
                .stdout
                .contains(name))
            .await
        );
        let proc_status = std::fs::read_to_string(format!("/proc/{}/status", next.pid()))
            .unwrap_or_else(|e| panic!("{e}"));
        let caught = proc_status
            .lines()
            .find_map(|line| u64::from_str_radix(line.strip_prefix("SigCgt:")?.trim(), 16).ok());
        assert!(
            caught.is_some_and(|bits| bits & (1 << 14) != 0),
            "IPC ready before SIGTERM registration"
        );
        next.send_sigterm();
        assert!(
            poll_until(LIMIT, || next.try_wait().is_some()).await,
            "restart hung"
        );
        let status = next.try_wait();
        assert!(
            status.is_some_and(|s| s.success()),
            "restart exit: {status:?}"
        );
        assert!(!self.wal.exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_marker_write() {
    rejected_marker(Fault::RejectWrite).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_marker_readback() {
    rejected_marker(Fault::RejectReadback).await;
}

async fn rejected_marker(fault: Fault) {
    let f = Fixture::new().await;
    let control = f.window("Unverified");
    assert_eq!(f.token(control), None);
    let mut relay = Relay::start(&f.x, control, f.atoms._AEROGRID_WINDOW_LIFETIME, fault);
    let mut daemon = f.start(&relay.display, &[]);
    relay.reached().await;
    wait_for_socket(&f.sock).await;
    assert!(
        !ipc_cmd(&f.sock, &["list-windows", "--all"])
            .stdout
            .contains("Unverified")
    );
    assert_eq!(
        f.token(control).map(|v| v.len()),
        (fault == Fault::RejectReadback).then_some(4)
    );
    f.hide(&daemon, f.window("Eligible")).await;
    f.check_control(control);
    daemon.send_sigterm();
    assert!(poll_until(LIMIT, || daemon.try_wait().is_some_and(|s| s.success())).await);
    f.check_control(control);
    f.restart("Unverified").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_during_adoption_after_replay() {
    let f = Fixture::new().await;
    let tile = f.window("Original");
    let mut first = f.start(&f.x.display, &["--no-watchdog"]);
    let token = f.hide(&first, tile).await;
    first.kill_sigkill();
    f.wait_for_redirect_release().await;
    let fresh = f.window("Fresh");
    assert_eq!(read_map_state(&f.conn, fresh), MapState::VIEWABLE);
    let mut relay = Relay::start(
        &f.x,
        fresh,
        f.atoms._AEROGRID_WINDOW_LIFETIME,
        Fault::Adoption,
    );
    let mut daemon = f.start(&relay.display, &[]);
    relay.reached().await;
    assert!(!f.wal.exists());
    relay.kill(&mut daemon);
    assert_eq!(observed_visibility(&f.conn, &f.atoms, tile), Some(true));
    assert_eq!(f.token(tile), Some(token));
    assert_eq!(read_geom(&f.conn, tile), (0, 0, 3840, 1080));
    assert_eq!(f.token(fresh).map(|v| v.len()), Some(4));
    f.check_control(fresh);
    f.restart("Fresh").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_during_shutdown_remap() {
    crash_hidden(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_during_topology_refresh() {
    crash_hidden(true).await;
}

async fn crash_hidden(topology: bool) {
    let f = Fixture::new().await;
    let tile = f.window("Original");
    let control = f.window("Control");
    let marker = f.atoms._AEROGRID_WINDOW_LIFETIME;
    assert!(
        f.conn
            .change_property8(
                PropMode::REPLACE,
                control,
                marker,
                AtomEnum::STRING,
                b"invalid"
            )
            .is_ok_and(|c| c.check().is_ok())
    );
    let fault = if topology {
        let left = f
            .conn
            .intern_atom(false, b"LEFT")
            .unwrap_or_else(|e| panic!("{e}"))
            .reply()
            .unwrap_or_else(|e| panic!("{e}"))
            .atom;
        Fault::Topology(left)
    } else {
        Fault::Shutdown
    };
    let mut relay = Relay::start(&f.x, tile, marker, fault);
    let mut daemon = f.start(&relay.display, &[]);
    let token = f.hide(&daemon, tile).await;
    f.check_control(control);
    if topology {
        f.x.configure_dual_monitors();
        // Xvfb need not emit a screen-size event for virtual monitors.
        // A dock strut forces a fresh GetMonitors; intercept the new LEFT name.
        create_top_dock(&f.conn, f.root, &f.atoms, 30, 1919);
    } else {
        daemon.send_sigterm();
    }
    relay.reached().await;
    assert!(journal_matches_hidden(&f.wal, daemon.pid(), &[tile]));
    relay.kill(&mut daemon);
    assert!(
        poll_until(LIMIT, || !f.wal.exists()
            && observed_visibility(&f.conn, &f.atoms, tile) == Some(true))
        .await,
        "wal={}, map={:?}, wm={:?}, hidden={}, relay ended={}",
        f.wal.exists(),
        read_map_state(&f.conn, tile),
        read_wm_state_code(&f.conn, &f.atoms, tile),
        has_hidden_atom(&f.conn, &f.atoms, tile),
        relay.task.is_finished()
    );
    assert_eq!(f.token(tile), Some(token));
    assert_eq!(read_geom(&f.conn, tile), (0, 0, 3840, 1080));
    f.check_control(control);
    f.restart("Original").await;
    f.check_control(control);
}
