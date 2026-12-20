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
use tokio::time::{sleep, timeout};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, MapState, WindowClass};
use x11rb::rust_connection::RustConnection;
use zbus::zvariant::{OwnedObjectPath, Value};

const LIMIT: Duration = Duration::from_secs(5);
const LOGIN: &str = "org.freedesktop.login1";
const MANAGER: &str = "/org/freedesktop/login1";
const SESSION: &str = "/org/freedesktop/login1/session/test";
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

#[derive(Default)]
struct Login {
    requested_pid: Option<u32>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Login {
    #[zbus(name = "GetSessionByPID")]
    fn session(&mut self, pid: u32) -> OwnedObjectPath {
        self.requested_pid = Some(pid);
        SESSION.try_into().unwrap()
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

    async fn hint(&self, active: bool) {
        let changed = std::collections::HashMap::from([("LockedHint", Value::Bool(active))]);
        self.conn
            .emit_signal(
                None::<&str>,
                SESSION,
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

    async fn suspend(&self, active: bool) {
        self.conn
            .emit_signal(
                None::<&str>,
                MANAGER,
                "org.freedesktop.login1.Manager",
                "PrepareForSleep",
                &(active,),
            )
            .await
            .unwrap();
    }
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
        let daemon = Command::new(env!("CARGO_BIN_EXE_aerospaced"))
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
        IpcClient::new(IpcClientConfig::new(self.sock.clone()))
            .send_request(&ClientRequest::new(
                args.iter().map(|s| (*s).to_owned()).collect(),
                String::new(),
                None,
                None,
            ))
            .is_ok_and(|a| a.exit_code == 0)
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
    system
        .conn
        .object_server()
        .at(MANAGER, Login::default())
        .await
        .unwrap();
    system.conn.request_name(LOGIN).await.unwrap();
    session.conn.request_name(SAVER).await.unwrap();
    let d = Desktop::start(&session.address, &system.address).await;
    session.subscribed("ActiveChanged", SAVER).await;
    system.subscribed("PropertiesChanged", SESSION).await;
    system.subscribed("NameOwnerChanged", LOGIN).await;
    let login = system
        .conn
        .object_server()
        .interface::<_, Login>(MANAGER)
        .await
        .unwrap();
    assert_eq!(login.get().await.requested_pid, d.daemon.id());
    system.suspend(true).await;
    d.remains_visible(100).await;
    assert!(d.command(&["workspace", "2"]));
    d.remains_visible(200).await;
    system.hint(true).await;
    system.suspend(false).await;
    d.remains_visible(1650).await;
    system.hint(false).await;
    d.remains_visible(300).await;
    session.saver(true).await;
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
    bus.conn
        .object_server()
        .at(MANAGER, Login::default())
        .await
        .unwrap();
    bus.conn.request_name(LOGIN).await.unwrap();
    let d = Desktop::start(MISSING, &bus.address).await;
    bus.subscribed("PropertiesChanged", SESSION).await;
    bus.subscribed("NameOwnerChanged", LOGIN).await;
    bus.hint(true).await;
    d.remains_visible(100).await;
    assert!(d.command(&["workspace", "2"]));
    bus.conn.release_name(LOGIN).await.unwrap();
    d.remains_visible(1650).await;
    let replacement = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    replacement.request_name(LOGIN).await.unwrap();
    let replacement = Bus {
        conn: replacement,
        ..bus
    };
    replacement.hint(false).await;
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
    d.remains_visible(100).await;
    assert!(d.command(&["workspace", "2"]));
    bus.conn.release_name(SAVER).await.unwrap();
    bus.child.kill().await.unwrap();
    d.remains_visible(1650).await;
    d.stop().await;
}
