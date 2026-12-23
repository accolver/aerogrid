#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

//! #283: real X11 daemon, isolated system and session buses, real IPC and X map state.
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use aero_ipc::ClientRequest;
use aero_ipc::client::{IpcClient, IpcClientConfig};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, MapState, WindowClass};
use x11rb::rust_connection::RustConnection;
use zbus::zvariant::{OwnedObjectPath, Value};

const LIMIT: Duration = Duration::from_secs(5);
const LOGIN: &str = "org.freedesktop.login1";
const MANAGER: &str = "/org/freedesktop/login1";
const SESSION: &str = "/org/freedesktop/login1/session/test";
const REPLACEMENT: &str = "/org/freedesktop/login1/session/replacement";
const SAVER: &str = "org.freedesktop.ScreenSaver";
const MISSING: &str = "unix:path=/dev/null/missing";

async fn launch(program: &str, args: &[&str]) -> (Child, String) {
    let mut child = Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    assert!(
        timeout(LIMIT, reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap()
            > 0
    );
    (child, line.trim().to_owned())
}

enum Lookup {
    Suspend,
    Hint(bool),
    Hold(oneshot::Sender<()>, oneshot::Receiver<()>),
}

struct Login {
    path: &'static str,
    requested_pid: Option<u32>,
    lookup: Option<Lookup>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Login {
    #[zbus(name = "GetSessionByPID")]
    async fn session(
        &mut self,
        pid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> OwnedObjectPath {
        self.requested_pid = Some(pid);
        // Emit once, in wire order before the method reply. A second
        // GetSessionByPID cannot rescue a lost notification.
        match self.lookup.take() {
            Some(Lookup::Suspend) => suspend(conn, true).await,
            Some(Lookup::Hint(active)) => {
                hint(conn, self.path, active).await;
                // More than a zbus receive queue of unrelated transitions
                // must not evict our one notification or stall the reply.
                for i in 0..80 {
                    hint(conn, "/org/freedesktop/login1/session/other", i % 2 == 0).await;
                }
            }
            Some(Lookup::Hold(started, release)) => {
                hint(conn, self.path, true).await;
                started.send(()).unwrap();
                release.await.unwrap();
            }
            None => {}
        }
        self.path.try_into().unwrap()
    }
}

struct Bus {
    child: Child,
    address: String,
    conn: zbus::Connection,
}

impl Bus {
    async fn start() -> Self {
        let (child, address) = launch(
            "dbus-daemon",
            &["--session", "--nofork", "--print-address=1"],
        )
        .await;
        let conn = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        Self {
            child,
            address,
            conn,
        }
    }

    async fn subscribed(&self, member: &str, source: &str) {
        let stats = zbus::Proxy::new(
            &self.conn,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus.Debug.Stats",
        )
        .await
        .unwrap();
        timeout(LIMIT, async {
            loop {
                let rules: std::collections::HashMap<String, Vec<String>> =
                    stats.call("GetAllMatchRules", &()).await.unwrap();
                if rules
                    .values()
                    .flatten()
                    .any(|rule| rule.contains(member) && rule.contains(source))
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing {member} subscription"));
    }

    async fn saver(&self, active: bool) {
        self.conn
            .emit_signal(
                None::<&str>,
                "/ScreenSaver",
                SAVER,
                "ActiveChanged",
                &(active,),
            )
            .await
            .unwrap();
    }

    async fn own_login(&self, path: &'static str, lookup: Lookup) {
        self.conn
            .object_server()
            .at(
                MANAGER,
                Login {
                    path,
                    requested_pid: None,
                    lookup: Some(lookup),
                },
            )
            .await
            .unwrap();
        self.conn.request_name(LOGIN).await.unwrap();
    }
}

async fn hint(conn: &zbus::Connection, path: &str, active: bool) {
    let changed = std::collections::HashMap::from([("LockedHint", Value::Bool(active))]);
    conn.emit_signal(
        None::<&str>,
        path,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &(
            "org.freedesktop.login1.Session",
            changed,
            Vec::<String>::new(),
        ),
    )
    .await
    .unwrap();
}

async fn suspend(conn: &zbus::Connection, active: bool) {
    conn.emit_signal(
        None::<&str>,
        MANAGER,
        "org.freedesktop.login1.Manager",
        "PrepareForSleep",
        &(active,),
    )
    .await
    .unwrap();
}

struct Desktop {
    daemon: Child,
    sock: PathBuf,
    conn: RustConnection,
    win: u32,
    _server: Child,
    _home: tempfile::TempDir,
}

impl Desktop {
    async fn start(session: &str, system: &str) -> Self {
        let (server, display) = launch(
            "Xvfb",
            &["-displayfd", "1", "-screen", "0", "800x600x24", "-noreset"],
        )
        .await;
        let display = format!(":{display}");
        let home = tempfile::tempdir().unwrap();
        let sock = home.path().join("run/s.sock");
        let config = home.path().join("config.toml");
        std::fs::write(
            &config,
            "config-version = 2\n[mode.main.binding]\nalt-2 = 'workspace 2'\n",
        )
        .unwrap();
        let daemon = Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"))
            .env("DBUS_SESSION_BUS_ADDRESS", session)
            .env("DBUS_SYSTEM_BUS_ADDRESS", system)
            .arg("--no-watchdog")
            .args(["--backend", "x11", "--display", &display, "--socket"])
            .arg(&sock)
            .arg("--wal-path")
            .arg(home.path().join("state/recovery.json"))
            .arg("--config-path")
            .arg(config)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (conn, screen) = RustConnection::connect(Some(&display)).unwrap();
        let win = conn.generate_id().unwrap();
        let root = conn.setup().roots[screen].root;
        conn.create_window(
            0,
            win,
            root,
            0,
            0,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(win).unwrap().check().unwrap();
        let desktop = Self {
            daemon,
            sock,
            conn,
            win,
            _server: server,
            _home: home,
        };
        timeout(LIMIT, async {
            while !desktop.command(&["list-monitors"])
                || desktop
                    .conn
                    .get_geometry(win)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .width
                    != 800
            {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        desktop
    }

    fn command(&self, args: &[&str]) -> bool {
        self.query(args).is_some()
    }

    fn query(&self, args: &[&str]) -> Option<String> {
        IpcClient::new(IpcClientConfig::new(self.sock.clone()))
            .send_request(&ClientRequest::new(
                args.iter().map(|s| (*s).to_owned()).collect(),
                String::new(),
                None,
                None,
            ))
            .ok()
            .filter(|a| a.exit_code == 0)
            .map(|a| a.stdout)
    }

    async fn wait_session(&self, expected: &str) {
        self.wait_session_with_map(expected, MapState::VIEWABLE)
            .await;
    }

    async fn wait_session_with_map(&self, expected: &str, map: MapState) {
        let id = self
            .query(&["list-windows", "--all", "--format", "%{window-id}"])
            .unwrap();
        let expected = format!("x11_session: {expected}");
        timeout(LIMIT, async {
            loop {
                let snapshot = self
                    .query(&["debug-windows", "--window-id", id.trim()])
                    .unwrap();
                assert_eq!(self.state(), map);
                if snapshot.lines().any(|line| line == expected) {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Brain never reported {expected}"));
    }

    fn state(&self) -> MapState {
        self.conn
            .get_window_attributes(self.win)
            .unwrap()
            .reply()
            .unwrap()
            .map_state
    }

    async fn remains_visible(&self, ms: u64) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(ms) {
            assert!(self.command(&["list-windows", "--all"]));
            assert_eq!(self.state(), MapState::VIEWABLE);
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn hides(&self) {
        timeout(LIMIT, async {
            while self.state() != MapState::UNMAPPED {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn stop(mut self) {
        aero_ipc::unix_sec::send_sigterm(self.daemon.id().unwrap()).unwrap();
        assert!(
            timeout(LIMIT, self.daemon.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert_eq!(self.state(), MapState::VIEWABLE);
    }
}

#[tokio::test]
async fn wake_while_locked_then_relock_during_grace() {
    let session = Bus::start().await;
    let system = Bus::start().await;
    system.own_login(SESSION, Lookup::Suspend).await;
    session.conn.request_name(SAVER).await.unwrap();
    let d = Desktop::start(&session.address, &system.address).await;
    session.subscribed("ActiveChanged", SAVER).await;
    system.subscribed("NameOwnerChanged", LOGIN).await;
    d.wait_session("locked").await;
    let login = system
        .conn
        .object_server()
        .interface::<_, Login>(MANAGER)
        .await
        .unwrap();
    assert_eq!(login.get().await.requested_pid, d.daemon.id());
    assert!(d.command(&["workspace", "2"]));
    d.remains_visible(200).await;
    hint(&system.conn, SESSION, true).await;
    suspend(&system.conn, false).await;
    d.remains_visible(1650).await;
    hint(&system.conn, SESSION, false).await;
    d.wait_session("grace").await;
    session.saver(true).await;
    d.wait_session("locked").await;
    d.remains_visible(1600).await;
    let unlock = Instant::now();
    session.saver(false).await;
    d.hides().await;
    assert!(unlock.elapsed() >= Duration::from_millis(1500));
    d.stop().await;
}

#[tokio::test]
async fn system_only_survives_login_service_replacement() {
    let bus = Bus::start().await;
    bus.own_login(SESSION, Lookup::Hint(true)).await;
    let d = Desktop::start(MISSING, &bus.address).await;
    bus.subscribed("NameOwnerChanged", LOGIN).await;
    d.wait_session("locked").await;
    bus.subscribed("PropertiesChanged", "org.freedesktop.login1.Session")
        .await;
    assert!(d.command(&["workspace", "2"]));
    bus.conn.release_name(LOGIN).await.unwrap();
    d.remains_visible(1650).await;
    let replacement = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let replacement = Bus {
        conn: replacement,
        ..bus
    };
    let before = Instant::now();
    replacement
        .own_login(REPLACEMENT, Lookup::Hint(false))
        .await;
    d.wait_session("grace").await;
    d.hides().await;
    assert!(before.elapsed() >= Duration::from_millis(1500));
    d.stop().await;
}

#[tokio::test]
async fn sleep_and_wake_do_not_wait_for_stalled_session_lookup() {
    let bus = Bus::start().await;
    let (started, entered) = oneshot::channel();
    let (release, held) = oneshot::channel();
    bus.own_login(SESSION, Lookup::Hold(started, held)).await;
    let d = Desktop::start(MISSING, &bus.address).await;
    timeout(LIMIT, entered).await.unwrap().unwrap();
    timeout(Duration::from_millis(750), async {
        suspend(&bus.conn, true).await;
        d.wait_session("locked").await;
        assert!(d.command(&["workspace", "2"]));
        suspend(&bus.conn, false).await;
        d.wait_session("grace").await;
    })
    .await
    .unwrap();
    d.hides().await;
    release.send(()).unwrap();
    // Barrier: the timed-out reply (and its buffered true) must not be
    // accepted. A fresh sleep/wake still settles normally on this owner.
    let login = bus
        .conn
        .object_server()
        .interface::<_, Login>(MANAGER)
        .await
        .unwrap();
    assert_eq!(login.get().await.requested_pid, d.daemon.id());
    suspend(&bus.conn, true).await;
    d.wait_session_with_map("locked", MapState::UNMAPPED).await;
    suspend(&bus.conn, false).await;
    d.wait_session_with_map("grace", MapState::UNMAPPED).await;
    assert!(d.command(&["workspace", "1"]));
    timeout(LIMIT, async {
        while d.state() != MapState::VIEWABLE {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    d.stop().await;
}

#[tokio::test]
async fn replacement_before_old_reply_discards_the_old_lookup_and_its_hints() {
    let bus = Bus::start().await;
    let (started, entered) = oneshot::channel();
    let (release, held) = oneshot::channel();
    bus.own_login(SESSION, Lookup::Hold(started, held)).await;
    let d = Desktop::start(MISSING, &bus.address).await;
    timeout(LIMIT, entered).await.unwrap().unwrap();
    let old = bus.conn.clone();
    old.release_name(LOGIN).await.unwrap();
    let replacement = Bus {
        conn: zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap(),
        ..bus
    };
    replacement.own_login(REPLACEMENT, Lookup::Hint(true)).await;
    timeout(Duration::from_millis(750), d.wait_session("locked"))
        .await
        .unwrap();
    assert!(d.command(&["workspace", "2"]));
    release.send(()).unwrap();
    hint(&replacement.conn, SESSION, false).await;
    d.remains_visible(1650).await;
    hint(&replacement.conn, REPLACEMENT, false).await;
    d.wait_session("grace").await;
    d.hides().await;
    d.stop().await;
}

#[tokio::test]
async fn missing_buses_and_absent_services_allow_normal_switches() {
    let bus = Bus::start().await;
    for address in [MISSING, &bus.address] {
        let d = Desktop::start(address, address).await;
        if address != MISSING {
            bus.subscribed("ActiveChanged", SAVER).await;
            bus.subscribed("NameOwnerChanged", LOGIN).await;
        }
        assert!(d.command(&["workspace", "2"]));
        d.hides().await;
        d.stop().await;
    }
}

#[tokio::test]
async fn stalled_session_handshake_cannot_block_startup_or_teardown() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("bus");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let d = Desktop::start(&format!("unix:path={}", path.display()), MISSING).await;
    let (mut stream, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    let first = timeout(LIMIT, tokio::io::AsyncReadExt::read_u8(&mut stream))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, 0, "D-Bus auth starts with NUL");
    d.stop().await;
    let mut handshake = Vec::new();
    timeout(
        LIMIT,
        tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut handshake),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn loss_of_locker_and_bus_is_not_an_unlock() {
    let mut bus = Bus::start().await;
    bus.conn.request_name(SAVER).await.unwrap();
    let d = Desktop::start(&bus.address, MISSING).await;
    bus.subscribed("ActiveChanged", SAVER).await;
    bus.saver(true).await;
    d.wait_session("locked").await;
    assert!(d.command(&["workspace", "2"]));
    bus.conn.release_name(SAVER).await.unwrap();
    bus.child.kill().await.unwrap();
    d.remains_visible(1650).await;
    d.stop().await;
}
