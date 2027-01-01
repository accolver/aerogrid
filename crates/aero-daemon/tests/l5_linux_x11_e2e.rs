#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

//! L5 Real-OS Linux X11 E2E Harness (`Xvfb + RANDR + XTEST`) & Dynamic-Link Audit
//! (`TDD.md §8.1–§8.2, §10.2, §12.1 L5`, `AGENTS.md §2.2–§2.4`).
//!
//! Spawns real `Xvfb`, real `xrandr --setmonitor` dual virtual monitors, real `aerogrid-daemon`
//! processes (with Layer-2 `--watchdog`), real `x11rb` client windows, and real `XTEST`
//! keystrokes — zero mocks, zero `std::thread::sleep`.

#[path = "linux_x11/recovery_boundaries.rs"]
mod recovery_boundaries;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use aero_backend_linux_x11::atoms::{X11Atoms, intern_all_atoms};
use aero_backend_linux_x11::icccm::{WM_STATE_ICONIC, WM_STATE_NORMAL};
use aero_backend_linux_x11::keymap::X11Keymap;
use aero_ipc::ClientRequest;
use aero_ipc::client::{IpcClient, IpcClientConfig};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt as XprotoExt, CreateWindowAux, EventMask, MapState, PropMode, UnmapNotifyEvent,
    Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

#[path = "x11/delayed_publication.rs"]
mod delayed_publication;
#[path = "x11/plan_reversal.rs"]
mod plan_reversal;

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn send_sigterm(&self) {
        let res = aero_ipc::unix_sec::send_sigterm(self.pid());
        assert!(
            res.is_ok(),
            "failed to send SIGTERM to pid {}: {res:?}",
            self.pid()
        );
    }

    fn kill_sigkill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct XvfbSession {
    display: String,
    _xvfb: ChildGuard,
}

impl XvfbSession {
    async fn start(width: u32, height: u32) -> Self {
        let screen_spec = format!("{width}x{height}x24");
        let child = match Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                &screen_spec,
                "-ac",
                "-noreset",
                "+extension",
                "RANDR",
                "+extension",
                "XTEST",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(err) => panic!("failed to spawn Xvfb: {err}"),
        };
        // Wrap in `ChildGuard` immediately after spawn so early panics never orphan Xvfb (`M6`).
        let mut guard = ChildGuard { child };
        let Some(stdout) = guard.child.stdout.take() else {
            panic!("Xvfb stdout pipe missing");
        };
        let display_num = match tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            let mut reader = BufReader::new(stdout);
            reader.read_line(&mut line).map(|_| line)
        })
        .await
        {
            Ok(Ok(line)) => line.trim().to_owned(),
            other => panic!("failed reading Xvfb -displayfd output: {other:?}"),
        };
        assert!(
            !display_num.is_empty() && display_num.chars().all(|c| c.is_ascii_digit()),
            "invalid Xvfb display number '{display_num}'"
        );
        let display = format!(":{display_num}");
        assert!(
            RustConnection::connect(Some(&display)).is_ok(),
            "Xvfb {display} not connectable after -displayfd readiness"
        );
        Self {
            display,
            _xvfb: guard,
        }
    }

    fn configure_dual_monitors(&self) {
        let out1 = Command::new("xrandr")
            .env("DISPLAY", &self.display)
            .args(["--setmonitor", "LEFT", "1920/500x1080/280+0+0", "screen"])
            .output();
        assert!(
            out1.as_ref().is_ok_and(|o| o.status.success()),
            "xrandr LEFT failed: {out1:?}"
        );
        let out2 = Command::new("xrandr")
            .env("DISPLAY", &self.display)
            .args(["--setmonitor", "RIGHT", "1920/500x1080/280+1920+0", "none"])
            .output();
        assert!(
            out2.as_ref().is_ok_and(|o| o.status.success()),
            "xrandr RIGHT failed: {out2:?}"
        );
    }
}

async fn wait_for_socket(sock: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if sock.exists() {
            let client = IpcClient::new(IpcClientConfig::new(sock.to_path_buf()));
            if client
                .send_request(&ClientRequest::new(
                    vec!["list-monitors".to_owned()],
                    String::new(),
                    None,
                    None,
                ))
                .is_ok()
            {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "aerogrid-daemon IPC socket '{}' never became ready",
        sock.display()
    );
}

fn ipc_cmd(sock: &Path, args: &[&str]) -> aero_ipc::ServerAnswer {
    let client = IpcClient::new(IpcClientConfig::new(sock.to_path_buf()));
    let req = ClientRequest::new(
        args.iter().map(|s| (*s).to_owned()).collect(),
        String::new(),
        None,
        None,
    );
    match client.send_request(&req) {
        Ok(ans) => ans,
        Err(err) => panic!("IPC command {args:?} failed: {err}"),
    }
}

fn spawn_aerogrid_daemon(
    display: &str,
    sock: &Path,
    wal: &Path,
    cfg: &Path,
    extra_args: &[&str],
) -> ChildGuard {
    spawn_with_stderr(display, sock, wal, cfg, extra_args, Stdio::inherit())
}

fn scheduler_diagnostic() -> bool {
    cfg!(debug_assertions)
        && std::env::var_os("AEROGRID_L5_X11_SCHED").is_some_and(|v| v == "1")
        && std::env::var_os("AEROGRID_MEASURE_LOADED").is_none()
        && std::env::var_os("AEROGRID_LOADED_TIMINGS").is_none()
}

fn spawn_with_stderr(
    display: &str,
    sock: &Path,
    wal: &Path,
    cfg: &Path,
    extra_args: &[&str],
    stderr: Stdio,
) -> ChildGuard {
    let mut cmd = daemon_command(display, sock, wal, cfg);
    cmd.args(extra_args).stderr(stderr);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => panic!("failed to spawn aerogrid-daemon: {err}"),
    };
    ChildGuard { child }
}

fn daemon_command(display: &str, sock: &Path, wal: &Path, cfg: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"));
    cmd.args([
        "--backend",
        "x11",
        "--display",
        display,
        "--socket",
        sock.to_str().unwrap_or_default(),
        "--wal-path",
        wal.to_str().unwrap_or_default(),
        "--config-path",
        cfg.to_str().unwrap_or_default(),
    ])
    .env("AEROGRID_X11_WAL_TIMINGS", "1")
    .env_remove("AEROGRID_X11_WAL_SCHED")
    .stdout(Stdio::null());
    if scheduler_diagnostic() {
        cmd.env("AEROGRID_X11_WAL_SCHED", "1");
    }
    cmd
}

fn create_test_window(
    conn: &RustConnection,
    root: Window,
    atoms: &X11Atoms,
    title: &str,
    window_type: u32,
    gtk_extents: Option<[u32; 4]>,
    fixed_size: Option<(u32, u32)>,
) -> Window {
    let Ok(win) = conn.generate_id() else {
        panic!("generate_id failed");
    };
    create_at(
        conn,
        root,
        atoms,
        win,
        title,
        window_type,
        gtk_extents,
        fixed_size,
    )
}

#[allow(clippy::too_many_arguments)]
fn create_at(
    conn: &RustConnection,
    root: Window,
    atoms: &X11Atoms,
    win: Window,
    title: &str,
    window_type: u32,
    gtk_extents: Option<[u32; 4]>,
    fixed_size: Option<(u32, u32)>,
) -> Window {
    let aux = CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
    assert!(
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            50,
            50,
            400,
            300,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &aux,
        )
        .is_ok()
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_NAME,
        atoms.UTF8_STRING,
        title.as_bytes(),
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        atoms.WM_CLASS,
        AtomEnum::STRING,
        b"testclient\0TestClient\0",
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_PID,
        AtomEnum::CARDINAL,
        &[std::process::id()],
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_WINDOW_TYPE,
        AtomEnum::ATOM,
        &[window_type],
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.WM_PROTOCOLS,
        AtomEnum::ATOM,
        &[atoms.WM_DELETE_WINDOW],
    );
    if let Some(ext) = gtk_extents {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._GTK_FRAME_EXTENTS,
            AtomEnum::CARDINAL,
            &ext,
        );
    }
    if let Some((w, h)) = fixed_size {
        let mut hints = [0u32; 18];
        hints[0] = (1 << 4) | (1 << 5); // PMinSize | PMaxSize
        hints[5] = w;
        hints[6] = h;
        hints[7] = w;
        hints[8] = h;
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            &hints,
        );
    }
    let _ = conn.map_window(win);
    let _ = conn.flush();
    win
}

fn create_top_dock(
    conn: &RustConnection,
    root: Window,
    atoms: &X11Atoms,
    top_px: u32,
    end_x: u32,
) -> Window {
    let Ok(win) = conn.generate_id() else {
        panic!("generate_id failed");
    };
    assert!(
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            0,
            0,
            u16::try_from(end_x + 1).unwrap_or(1920),
            u16::try_from(top_px).unwrap_or(32),
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .is_ok()
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_WINDOW_TYPE,
        AtomEnum::ATOM,
        &[atoms._NET_WM_WINDOW_TYPE_DOCK],
    );
    let strut = [0, 0, top_px, 0, 0, 0, 0, 0, 0, end_x, 0, 0];
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_STRUT_PARTIAL,
        AtomEnum::CARDINAL,
        &strut,
    );
    let _ = conn.map_window(win);
    let _ = conn.flush();
    win
}

fn read_geom(conn: &RustConnection, win: Window) -> (i16, i16, u16, u16) {
    let Ok(cookie) = conn.get_geometry(win) else {
        panic!("get_geometry failed");
    };
    let Ok(g) = cookie.reply() else {
        panic!("get_geometry reply failed");
    };
    (g.x, g.y, g.width, g.height)
}

fn read_map_state(conn: &RustConnection, win: Window) -> MapState {
    conn.get_window_attributes(win)
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or(MapState::UNMAPPED, |a| a.map_state)
}

fn read_wm_state_code(conn: &RustConnection, atoms: &X11Atoms, win: Window) -> Option<u32> {
    conn.get_property(false, win, atoms.WM_STATE, atoms.WM_STATE, 0, 2)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()
}

fn has_state_atom(conn: &RustConnection, atoms: &X11Atoms, win: Window, target: u32) -> bool {
    conn.get_property(false, win, atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|mut it| it.any(|a| a == target)))
        .unwrap_or(false)
}

fn has_hidden_atom(conn: &RustConnection, atoms: &X11Atoms, win: Window) -> bool {
    has_state_atom(conn, atoms, win, atoms._NET_WM_STATE_HIDDEN)
}

fn read_input_focus(conn: &RustConnection) -> Window {
    conn.get_input_focus()
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or(x11rb::NONE, |r| r.focus)
}

fn read_net_active_window(conn: &RustConnection, root: Window, atoms: &X11Atoms) -> Option<Window> {
    conn.get_property(
        false,
        root,
        atoms._NET_ACTIVE_WINDOW,
        AtomEnum::WINDOW,
        0,
        1,
    )
    .ok()?
    .reply()
    .ok()?
    .value32()?
    .next()
}

fn inject_xtest_motion(conn: &RustConnection, root: Window, x: i16, y: i16) {
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
        0,
        0,
        root,
        x,
        y,
        0,
    );
    let _ = conn.flush();
}

fn inject_xtest_click(conn: &RustConnection, root: Window, x: i16, y: i16) {
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
        0,
        0,
        root,
        x,
        y,
        0,
    );
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
        1,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
        1,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.flush();
}

fn inject_xtest_chord(conn: &RustConnection, keymap: &X11Keymap, with_alt: bool, keysym: u32) {
    let alt_kc = keymap
        .keycodes_for_keysym(xkeysym::key::Alt_L)
        .first()
        .map(|(kc, _)| *kc);
    let key_kc = keymap
        .keycodes_for_keysym(keysym)
        .first()
        .map(|(kc, _)| *kc);
    let Some(key_kc) = key_kc else {
        panic!("no keycode for keysym 0x{keysym:x}");
    };
    if with_alt {
        let Some(alt) = alt_kc else {
            panic!("no Alt_L keycode in Xvfb keymap");
        };
        let _ = conn.xtest_fake_input(
            x11rb::protocol::xproto::KEY_PRESS_EVENT,
            alt,
            0,
            x11rb::NONE,
            0,
            0,
            0,
        );
    }
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::KEY_PRESS_EVENT,
        key_kc,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::KEY_RELEASE_EVENT,
        key_kc,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    if with_alt && let Some(alt) = alt_kc {
        let _ = conn.xtest_fake_input(
            x11rb::protocol::xproto::KEY_RELEASE_EVENT,
            alt,
            0,
            x11rb::NONE,
            0,
            0,
            0,
        );
    }
    let _ = conn.flush();
}

async fn poll_until<F>(timeout: Duration, mut pred: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    pred()
}

fn write_test_config(dir: &Path) -> PathBuf {
    let cfg = dir.join("aerogrid.toml");
    let toml = r"
config-version = 2
[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'
alt-4 = 'workspace 4'
alt-s = 'mode service'

[mode.service.binding]
w = 'workspace 3'
esc = 'mode main'
";
    assert!(std::fs::write(&cfg, toml).is_ok());
    cfg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_screen_uses_live_randr_output_and_allows_manual_move() {
    let xvfb = XvfbSession::start(3840, 1080).await;
    xvfb.configure_dual_monitors();
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = tmp.path().join("aerogrid.toml");
    assert!(
        std::fs::write(
            &cfg,
            "config-version = 2\nworkspace-default-monitor.M = 'RIGHT'\n"
        )
        .is_ok()
    );
    let _daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;
    let focused = || {
        ipc_cmd(
            &sock,
            &["list-monitors", "--focused", "--format", "%{monitor-name}"],
        )
        .stdout
    };
    assert_eq!(ipc_cmd(&sock, &["workspace", "M"]).exit_code, 0);
    assert_eq!(focused().trim(), "RIGHT");
    assert_eq!(
        ipc_cmd(&sock, &["move-workspace-to-monitor", "LEFT"]).exit_code,
        0
    );
    assert_eq!(focused().trim(), "LEFT");
    assert_eq!(ipc_cmd(&sock, &["reload-config"]).exit_code, 0);
    assert_eq!(focused().trim(), "LEFT");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l5_x11_dual_monitor_struts_tiling_gtk_extents_xtest_hotkeys_and_synthetic_unmap() {
    let xvfb = XvfbSession::start(3840, 1080).await;
    xvfb.configure_dual_monitors();

    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock_dir = tmp.path().join("run");
    let sock = sock_dir.join("s.sock");
    let wal = tmp.path().join("state").join("recovery.json");
    let cfg = write_test_config(tmp.path());

    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;

    let Ok((conn, screen_num)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("test client connect failed");
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("intern atoms failed");
    };

    // 1. Verify BOTH RandR monitors were discovered.
    let mons = ipc_cmd(&sock, &["list-monitors", "--json"]);
    assert_eq!(mons.exit_code, 0);
    assert!(
        mons.stdout.contains("LEFT") && mons.stdout.contains("RIGHT"),
        "monitors: {}",
        mons.stdout
    );

    // 2. Map a 32px top dock ONLY on LEFT monitor (x=0..=1919), plus WinA, GTK WinB, floating WinC.
    let _dock = create_top_dock(&conn, root, &atoms, 32, 1919);
    let win_a = create_test_window(
        &conn,
        root,
        &atoms,
        "WinA",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    let win_b = create_test_window(
        &conn,
        root,
        &atoms,
        "WinB",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        Some([20, 20, 10, 25]),
        None,
    );
    let _win_c = create_test_window(
        &conn,
        root,
        &atoms,
        "WinC",
        atoms._NET_WM_WINDOW_TYPE_DIALOG,
        None,
        Some((400, 300)),
    );

    // Wait for exact tiled partition on LEFT work area (0, 32, 1920, 1048):
    // WinA = (0, 32, 960, 1048), WinB visible = (960, 32, 960, 1048) -> outer = (940, 22, 1000, 1083)!
    let tiled_ok = poll_until(Duration::from_secs(4), || {
        read_geom(&conn, win_a) == (0, 32, 960, 1048)
            && read_geom(&conn, win_b) == (940, 22, 1000, 1083)
    })
    .await;
    assert!(
        tiled_ok,
        "unexpected tiled rects: WinA={:?}, WinB={:?}",
        read_geom(&conn, win_a),
        read_geom(&conn, win_b)
    );

    // 3. Hostile ConfigureRequest on tiling WinA MUST be rejected + receive synthetic ConfigureNotify!
    verify_synthetic_configure_rejection(&conn, win_a).await;

    // 4. Real XTEST hotkey injection + modal flow + ICCCM §4.1.4 synthetic UnmapNotify while hidden!
    verify_xtest_hotkeys_and_synthetic_unmap(&conn, root, &atoms, &sock, &wal, win_a, win_b).await;

    // 5. Clean SIGTERM restores remaining hidden WinB back to VIEWABLE + NormalState!
    daemon.send_sigterm();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win_b) == MapState::VIEWABLE
                && !has_hidden_atom(&conn, &atoms, win_b)
        })
        .await,
        "SIGTERM clean shutdown MUST remap hidden WinB"
    );
    assert!(
        poll_until(Duration::from_secs(3), || daemon.try_wait().is_some()).await,
        "daemon must exit cleanly after SIGTERM"
    );
}

async fn verify_synthetic_configure_rejection(conn: &RustConnection, win_a: Window) {
    while conn.poll_for_event().ok().flatten().is_some() {}
    let _ = conn.configure_window(
        win_a,
        &ConfigureWindowAux::new()
            .x(100)
            .y(100)
            .width(300)
            .height(300),
    );
    let _ = conn.flush();
    let mut got_synthetic_configure = false;
    let syn_ok = poll_until(Duration::from_secs(2), || {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            if !ev.server_generated()
                && let Event::ConfigureNotify(cn) = ev
                && cn.window == win_a
                && cn.x == 0
                && cn.y == 32
                && cn.width == 960
                && cn.height == 1048
            {
                got_synthetic_configure = true;
            }
        }
        got_synthetic_configure
    })
    .await;
    assert!(
        syn_ok,
        "tiling window MUST receive ICCCM §4.1.5 synthetic ConfigureNotify"
    );
    assert_eq!(read_geom(conn, win_a), (0, 32, 960, 1048));
}

async fn verify_xtest_hotkeys_and_synthetic_unmap(
    conn: &RustConnection,
    root: Window,
    atoms: &X11Atoms,
    sock: &Path,
    wal: &Path,
    win_a: Window,
    win_b: Window,
) {
    let live_keymap = X11Keymap::load_live(conn);
    // On dual monitors (LEFT=ws 1, RIGHT=ws 2), Alt+2 focuses RIGHT while keeping WinA/WinB visible on LEFT!
    inject_xtest_chord(conn, &live_keymap, true, xkeysym::key::_2);
    assert!(
        poll_until(Duration::from_secs(2), || {
            ipc_cmd(sock, &["list-workspaces", "--focused"])
                .stdout
                .trim()
                == "2"
        })
        .await,
        "Alt+2 XTEST hotkey must focus workspace 2 on RIGHT monitor"
    );
    assert_eq!(read_map_state(conn, win_a), MapState::VIEWABLE);

    // Return to LEFT (Alt+1), then switch LEFT to workspace 4 (Alt+4) -> hides WinA & WinB!
    inject_xtest_chord(conn, &live_keymap, true, xkeysym::key::_1);
    assert!(
        poll_until(Duration::from_secs(2), || {
            ipc_cmd(sock, &["list-workspaces", "--focused"])
                .stdout
                .trim()
                == "1"
        })
        .await,
        "Alt+1 must focus workspace 1 on LEFT monitor"
    );
    inject_xtest_chord(conn, &live_keymap, true, xkeysym::key::_4);
    let hidden_ok = poll_until(Duration::from_secs(3), || {
        read_map_state(conn, win_a) == MapState::UNMAPPED
            && read_map_state(conn, win_b) == MapState::UNMAPPED
            && read_wm_state_code(conn, atoms, win_a) == Some(WM_STATE_ICONIC)
            && has_hidden_atom(conn, atoms, win_a)
    })
    .await;
    assert!(
        hidden_ok,
        "Alt+4 XTEST hotkey must switch LEFT monitor to workspace 4 and hide WinA/WinB"
    );
    assert!(wal.exists(), "2-phase WAL must exist on disk after hiding");

    // Real XTEST modal hotkey flow: Alt+s -> service mode -> bare `w` -> workspace 3 -> `esc` -> main!
    inject_xtest_chord(conn, &live_keymap, true, xkeysym::key::s);
    assert!(
        poll_until(Duration::from_secs(2), || {
            ipc_cmd(sock, &["list-modes", "--current"]).stdout.trim() == "service"
        })
        .await,
        "Alt+s must activate service mode"
    );
    inject_xtest_chord(conn, &live_keymap, false, xkeysym::key::w);
    assert!(
        poll_until(Duration::from_secs(2), || {
            ipc_cmd(sock, &["list-workspaces", "--focused"])
                .stdout
                .trim()
                == "3"
        })
        .await,
        "bare `w` in service mode must switch to workspace 3"
    );
    inject_xtest_chord(conn, &live_keymap, false, xkeysym::key::Escape);
    assert!(
        poll_until(Duration::from_secs(2), || {
            ipc_cmd(sock, &["list-modes", "--current"]).stdout.trim() == "main"
        })
        .await,
        "Esc in service mode must return to main mode"
    );

    // Synthetic ICCCM §4.1.4 UnmapNotify (`XWithdrawWindow`) while WinA is hidden MUST unmanage WinA!
    let withdraw = UnmapNotifyEvent {
        response_type: x11rb::protocol::xproto::UNMAP_NOTIFY_EVENT,
        sequence: 0,
        event: root,
        window: win_a,
        from_configure: false,
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        withdraw,
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(2), || {
            !ipc_cmd(sock, &["list-windows", "--all"])
                .stdout
                .contains("WinA")
        })
        .await,
        "synthetic UnmapNotify must unmanage hidden WinA immediately"
    );
}

fn observed_visibility(conn: &RustConnection, atoms: &X11Atoms, win: Window) -> Option<bool> {
    let map = conn
        .get_window_attributes(win)
        .ok()?
        .reply()
        .ok()?
        .map_state;
    let state = read_wm_state_code(conn, atoms, win)?;
    let reply = conn
        .get_property(false, win, atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 256)
        .ok()?
        .reply()
        .ok()?;
    if reply.bytes_after != 0 {
        return None;
    }
    let hidden =
        reply.type_ != x11rb::NONE && reply.value32()?.any(|a| a == atoms._NET_WM_STATE_HIDDEN);
    match (map, state, hidden) {
        (MapState::VIEWABLE, WM_STATE_NORMAL, false) => Some(true),
        (MapState::UNMAPPED, WM_STATE_ICONIC, true) => Some(false),
        _ => None,
    }
}

fn journal_matches_hidden(path: &Path, daemon_pid: u32, hidden: &[Window]) -> bool {
    journal_matches_client(path, daemon_pid, hidden, std::process::id())
}

fn journal_matches_client(
    path: &Path,
    daemon_pid: u32,
    hidden: &[Window],
    client_pid: u32,
) -> bool {
    let Ok(Some(doc)) = aero_daemon::wal::read_and_verify_wal(path) else {
        return false;
    };
    let entries = &doc.payload.entries;
    doc.payload.daemon_pid == daemon_pid
        && entries.len() == hidden.len()
        && hidden.iter().all(|&win| {
            entries.iter().any(|entry| {
                entry.handle.0 == u64::from(win)
                    && matches!(
                        entry.hide_method,
                        aero_platform::HideMethod::X11UnmapMarked(_)
                    )
                    && entry.pid == client_pid
            })
        })
}

fn drain_switch_events(conn: &RustConnection) {
    loop {
        match conn.poll_for_event() {
            Ok(None) => break,
            Ok(Some(_)) => {}
            Err(err) => panic!("lost pre-crash observations: {err}"),
        }
    }
}

fn soak_sample(pid: u32) -> [i64; 3] {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let rollup = std::fs::read_to_string(proc.join("smaps_rollup"))
        .unwrap_or_else(|e| panic!("smaps_rollup: {e}"));
    let kib = |name: &str| {
        rollup
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|s| s.trim().strip_suffix(" kB"))
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or_else(|| panic!("missing or invalid {name}"))
    };
    let count = |name: &str| {
        std::fs::read_dir(proc.join(name))
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .try_fold(0_i64, |n, entry| entry.map(|_| n + 1))
            .unwrap_or_else(|e| panic!("reading {name}: {e}"))
    };
    [
        kib("Private_Clean:") + kib("Private_Dirty:"),
        count("fd"),
        count("task"),
    ]
}

fn soak_duration() -> Option<Duration> {
    std::env::var_os("AEROGRID_X11_SOAK_SECONDS").map(|value| {
        let seconds = value
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|s| (1..=86400).contains(s))
            .unwrap_or_else(|| panic!("AEROGRID_X11_SOAK_SECONDS must be 1..=86400"));
        Duration::from_secs(seconds)
    })
}

fn churn_completion(pid: u32) -> impl FnMut(u64) -> bool {
    let duration = soak_duration();
    let started = Instant::now();
    let baseline = duration.map(|_| soak_sample(pid));
    let mut peak = baseline.unwrap_or_default();
    let mut next_sample = Duration::from_secs(60);
    move |turn| {
        let elapsed = started.elapsed();
        let done = turn >= 32 && duration.is_none_or(|limit| elapsed >= limit);
        if let Some(initial) = baseline
            && (done || elapsed >= next_sample)
        {
            let current = soak_sample(pid);
            peak = std::array::from_fn(|i| peak[i].max(current[i]));
            let delta: [i64; 3] = std::array::from_fn(|i| current[i] - initial[i]);
            eprintln!(
                "X11 {elapsed:?} switches={turn} [private_KiB, fds, tasks] initial={initial:?} current={current:?} peak={peak:?} delta={delta:?}"
            );
            next_sample = elapsed + Duration::from_secs(60);
        }
        done
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_startup_refuses_overwriting_unresolved_journal() {
    unresolved_journal(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_selection_clear_cannot_certify_late_durable_entry() {
    unresolved_journal(true).await;
}

async fn unresolved_journal(replace: bool) {
    use aero_daemon::wal::{
        DiskWalWriter, WAL_SCHEMA_VERSION, WalDocument, WalPayload, WalWriter, current_os_boot_id,
    };
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = create_test_window(
        &conn,
        root,
        &atoms,
        "Unresolved",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    assert!(conn.unmap_window(win).is_ok_and(|c| c.check().is_ok()));
    assert!(
        conn.delete_property(win, atoms._NET_WM_PID)
            .is_ok_and(|c| c.check().is_ok())
    );
    // The outgoing worker knows no hidden clients. Publish a real, sealed
    // late entry only after startup so it is absent from the actor snapshot.
    let mut outgoing = if replace {
        let daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
        wait_for_socket(&sock).await;
        Some(daemon)
    } else {
        None
    };
    let doc = WalDocument::seal(WalPayload {
        schema_version: WAL_SCHEMA_VERSION,
        daemon_pid: outgoing.as_ref().map_or(u32::MAX, ChildGuard::pid),
        os_boot_id: current_os_boot_id(),
        wal_seq: 9,
        updated_at_ms: 0,
        monitors: vec![],
        entries: vec![aero_platform::RecoveryEntry {
            handle: aero_platform::PlatformWindowHandle(u64::from(win)),
            pid: std::process::id(),
            process_start_time: 0,
            restore_rect: aero_platform::Rect::new(50, 50, 400, 300),
            parked_corner_pos: None,
            hide_method: if replace {
                aero_platform::HideMethod::X11UnmapMarked([1, 2, 3, 4])
            } else {
                aero_platform::HideMethod::X11Unmap
            },
            parked_size: None,
            taskbar_removed: false,
        }],
    })
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(DiskWalWriter::new(wal.clone()).write_wal(&doc).is_ok());
    let log = tmp.path().join("startup.stderr");
    let mut daemon = spawn_with_stderr(
        &xvfb.display,
        &sock,
        &wal,
        &cfg,
        if replace { &["--replace"] } else { &[] },
        std::fs::File::create(&log)
            .unwrap_or_else(|e| panic!("{e}"))
            .into(),
    );
    if let Some(d) = outgoing.as_mut() {
        assert!(
            poll_until(Duration::from_secs(3), || d
                .try_wait()
                .is_some_and(|s| s.success()))
            .await
        );
    }
    assert!(
        poll_until(Duration::from_secs(3), || daemon
            .try_wait()
            .is_some_and(|s| s.code() == Some(2)))
        .await
    );
    let diagnostic = std::fs::read_to_string(log).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        diagnostic.contains("unresolved X11 recovery journal"),
        "{diagnostic}"
    );
    assert_eq!(
        aero_daemon::wal::read_and_verify_wal(&wal).ok().flatten(),
        Some(doc)
    );
    assert_eq!(read_map_state(&conn, win), MapState::UNMAPPED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_stale_map_request_cannot_adopt_unmapped_successor() {
    queued_map_requests(0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_map_backlog_preserves_valid_request_and_rejects_recycled_one() {
    queued_map_requests(4200).await;
}

async fn queued_map_requests(backlog: u32) {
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
    let create = |title| {
        create_test_window(
            &conn,
            root,
            &atoms,
            title,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    };
    // Queue MapRequest, DestroyNotify, CreateNotify and a sentinel before
    // the WM can inspect the first resource. The successor never requests map.
    assert!(conn.grab_server().is_ok_and(|c| c.check().is_ok()));
    let recycled = create("Departing");
    let sentinel = create("Barrier");
    for i in 0..backlog {
        assert!(
            conn.change_property32(
                PropMode::REPLACE,
                root,
                atoms._AERO_TIMESTAMP,
                AtomEnum::CARDINAL,
                &[i]
            )
            .is_ok()
        );
    }
    assert!(
        conn.destroy_window(recycled)
            .is_ok_and(|c| c.check().is_ok())
    );
    assert!(
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            recycled,
            root,
            17,
            39,
            420,
            310,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
        )
        .is_ok_and(|c| c.check().is_ok())
    );
    assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
    let timeout = Duration::from_secs(3);
    assert!(poll_until(timeout, || read_input_focus(&conn) == sentinel).await);
    assert_eq!(read_map_state(&conn, recycled), MapState::UNMAPPED);
    assert_eq!(
        read_cardinal_vec(&conn, recycled, atoms._AEROGRID_WINDOW_LIFETIME),
        None
    );
    assert_eq!(read_geom(&conn, recycled), (17, 39, 420, 310));
    assert!(conn.map_window(recycled).is_ok_and(|c| c.check().is_ok()));
    assert!(
        poll_until(timeout, || observed_visibility(&conn, &atoms, recycled)
            == Some(true))
        .await
    );
    daemon.send_sigterm();
    assert!(poll_until(timeout, || daemon.try_wait().is_some_and(|s| s.success())).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_live_recycled_workspace() {
    live_identity("reuse").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_live_minimized_takeover() {
    live_identity("minimize").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_live_close_marker_changed() {
    live_identity("close").await;
}

async fn live_identity(case: &str) {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_ewmh_test_config(tmp.path());
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = create_test_window(
        &conn,
        root,
        &atoms,
        "Original",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    let timeout = Duration::from_secs(3);
    assert!(poll_until(timeout, || read_input_focus(&conn) == win).await);
    match case {
        "reuse" => {
            assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
            assert!(
                poll_until(timeout, || observed_visibility(&conn, &atoms, win)
                    == Some(false))
                .await
            );
            assert!(conn.destroy_window(win).is_ok_and(|c| c.check().is_ok()));
            assert!(
                poll_until(timeout, || ipc_cmd(&sock, &["list-windows", "--all"])
                    .stdout
                    .trim()
                    .is_empty())
                .await
            );
            create_at(
                &conn,
                root,
                &atoms,
                win,
                "Successor",
                atoms._NET_WM_WINDOW_TYPE_NORMAL,
                None,
                None,
            );
            assert!(
                poll_until(timeout, || ipc_cmd(
                    &sock,
                    &["list-windows", "--workspace", "2"]
                )
                .stdout
                .contains("Successor")
                    && read_input_focus(&conn) == win)
                .await
            );
        }
        "minimize" => {
            assert_eq!(ipc_cmd(&sock, &["macos-native-minimize"]).exit_code, 0);
            assert!(
                poll_until(timeout, || observed_visibility(&conn, &atoms, win)
                    == Some(false))
                .await
            );
            let next = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--replace"]);
            assert!(poll_until(timeout, || daemon.try_wait().is_some()).await);
            daemon = next;
            wait_for_socket(&sock).await;
            let clients = conn
                .get_property(false, root, atoms._NET_CLIENT_LIST, AtomEnum::WINDOW, 0, 32)
                .unwrap_or_else(|e| panic!("{e}"))
                .reply()
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(
                clients.value32().map(Iterator::collect::<Vec<_>>),
                Some(vec![win])
            );
            assert_eq!(observed_visibility(&conn, &atoms, win), Some(false));
            send_root_client_message(&conn, root, win, atoms._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
            assert!(
                poll_until(timeout, || read_input_focus(&conn) == win
                    && observed_visibility(&conn, &atoms, win) == Some(true))
                .await
            );
        }
        "close" => check_changed_marker_close(&conn, win, &atoms, &sock),
        _ => unreachable!(),
    }
    daemon.send_sigterm();
    assert!(poll_until(timeout, || daemon.try_wait().is_some_and(|s| s.success())).await);
}

fn check_changed_marker_close(conn: &RustConnection, win: Window, atoms: &X11Atoms, sock: &Path) {
    assert!(
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._AEROGRID_WINDOW_LIFETIME,
            AtomEnum::CARDINAL,
            &[1, 2, 3, 4]
        )
        .is_ok_and(|c| c.check().is_ok())
    );
    let result = ipc_cmd(sock, &["close"]);
    while let Ok(Some(event)) = conn.poll_for_event() {
        assert!(
            !matches!(event,Event::ClientMessage(cm) if cm.type_==atoms.WM_PROTOCOLS && cm.data.as_data32()[0]==atoms.WM_DELETE_WINDOW)
        );
    }
    assert_eq!(result.exit_code, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_malformed_marker_never_authorizes_a_hide() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let create = |name| {
        create_test_window(
            &conn,
            conn.setup().roots[screen].root,
            &atoms,
            name,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    };
    let control = create("Unverified");
    assert!(
        conn.change_property8(
            PropMode::REPLACE,
            control,
            atoms._AEROGRID_WINDOW_LIFETIME,
            AtomEnum::STRING,
            b"invalid"
        )
        .is_ok_and(|c| c.check().is_ok())
    );
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let managed = create("Eligible");
    let timeout = Duration::from_secs(3);
    assert!(poll_until(timeout, || read_geom(&conn, managed) == (0, 0, 1920, 1080)).await);
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(timeout, || observed_visibility(&conn, &atoms, managed)
            == Some(false)
            && journal_matches_hidden(&wal, daemon.pid(), &[managed]))
        .await
    );
    assert_eq!(read_map_state(&conn, control), MapState::VIEWABLE);
    assert_eq!(read_geom(&conn, control), (50, 50, 400, 300));
    daemon.send_sigterm();
    assert!(poll_until(timeout, || daemon.try_wait().is_some_and(|s| s.success())).await);
    assert_eq!(observed_visibility(&conn, &atoms, managed), Some(true));
    assert_eq!(read_map_state(&conn, control), MapState::VIEWABLE);
    assert_eq!(read_geom(&conn, control), (50, 50, 400, 300));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_replay_recovers_pidless_survivor() {
    replay_adopted_lifetime(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_replay_does_not_map_recycled_xid_in_same_process() {
    replay_adopted_lifetime(true).await;
}

#[allow(clippy::too_many_lines)]
async fn replay_adopted_lifetime(recycle: bool) {
    use std::os::unix::process::ExitStatusExt;
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let win = create_test_window(
        &conn,
        root,
        &atoms,
        "Lifetime",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    if !recycle {
        assert!(
            conn.delete_property(win, atoms._NET_WM_PID)
                .is_ok_and(|c| c.check().is_ok())
        );
    }
    assert_eq!(read_map_state(&conn, win), MapState::VIEWABLE);
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;
    let timeout = Duration::from_secs(3);
    assert!(poll_until(timeout, || read_geom(&conn, win) == (0, 0, 1920, 1080)).await);
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(timeout, || observed_visibility(&conn, &atoms, win)
            == Some(false))
        .await
    );
    assert!(daemon.child.kill().is_ok());
    assert_eq!(daemon.child.wait().ok().and_then(|s| s.signal()), Some(9));
    let doc = aero_daemon::wal::read_and_verify_wal(&wal)
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("missing WAL"));
    assert_eq!(doc.payload.daemon_pid, daemon.pid());
    assert_eq!(doc.payload.entries.len(), 1);
    let entry = &doc.payload.entries[0];
    assert_eq!(entry.handle.0, u64::from(win));
    if recycle {
        assert_eq!(entry.pid, std::process::id());
        assert!(conn.destroy_window(win).is_ok_and(|c| c.check().is_ok()));
        assert!(
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                17,
                39,
                420,
                310,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new()
            )
            .is_ok_and(|c| c.check().is_ok())
        );
        assert!(
            conn.change_property32(
                PropMode::REPLACE,
                win,
                atoms._NET_WM_PID,
                AtomEnum::CARDINAL,
                &[entry.pid]
            )
            .is_ok_and(|c| c.check().is_ok())
        );
    } else {
        assert_eq!(entry.pid, 0);
    }
    let result = aero_backend_linux_x11::recover_x11_windows_from_wal(
        Some(&xvfb.display),
        &doc.payload.entries,
    );
    if recycle {
        assert_eq!(read_map_state(&conn, win), MapState::UNMAPPED);
        assert_eq!(read_geom(&conn, win), (17, 39, 420, 310));
        assert_eq!(read_wm_state_code(&conn, &atoms, win), None);
        assert_eq!(result.restored, 0);
        assert_eq!(result.failed, 1);
        for (words, failures) in [
            (&[1, 2, 3][..], 1),
            (&[1, 2, 3, 4, 5][..], 1),
            (&[1, 2, 3, 4][..], 0),
        ] {
            assert!(
                conn.change_property32(
                    PropMode::REPLACE,
                    win,
                    atoms._AEROGRID_WINDOW_LIFETIME,
                    AtomEnum::CARDINAL,
                    words
                )
                .is_ok_and(|c| c.check().is_ok())
            );
            let result = aero_backend_linux_x11::recover_x11_windows_from_wal(
                Some(&xvfb.display),
                &doc.payload.entries,
            );
            assert_eq!(result.restored, 0);
            assert_eq!(result.failed, failures);
            assert_eq!(read_map_state(&conn, win), MapState::UNMAPPED);
            assert_eq!(read_wm_state_code(&conn, &atoms, win), None);
        }
    } else {
        assert_eq!(
            result,
            aero_platform::RestoreSummary {
                restored: 1,
                failed: 0
            }
        );
        assert_eq!(observed_visibility(&conn, &atoms, win), Some(true));
        assert_eq!(read_geom(&conn, win), (0, 0, 1920, 1080));
        let mut restarted = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
        wait_for_socket(&sock).await;
        assert!(matches!(wal.try_exists(), Ok(false)));
        assert!(
            ipc_cmd(&sock, &["list-windows", "--all"])
                .stdout
                .contains("Lifetime")
        );
        restarted.send_sigterm();
        assert!(
            poll_until(timeout, || restarted
                .try_wait()
                .is_some_and(|s| s.success()))
            .await
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_replay_requires_identity_and_actual_mapping() {
    use aero_backend_linux_x11::recover_x11_windows_from_wal;
    let xvfb = XvfbSession::start(1920, 1080).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = create_test_window(
        &conn,
        root,
        &atoms,
        "Replay",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    assert!(conn.unmap_window(win).is_ok_and(|c| c.check().is_ok()));
    let pid = std::process::id();
    let entry = aero_platform::RecoveryEntry {
        handle: aero_platform::PlatformWindowHandle(u64::from(win)),
        pid,
        process_start_time: aero_backend_linux_x11::icccm::read_proc_start_time(pid)
            .unwrap_or_else(|| panic!("missing process start")),
        restore_rect: aero_platform::Rect::new(50, 50, 400, 300),
        parked_corner_pos: None,
        hide_method: aero_platform::HideMethod::X11Unmap,
        parked_size: None,
        taskbar_removed: false,
    };
    let replay = |e| recover_x11_windows_from_wal(Some(&xvfb.display), &[e]);
    assert!(
        conn.delete_property(win, atoms._NET_WM_PID)
            .is_ok_and(|c| c.check().is_ok())
    );
    assert_eq!(replay(entry.clone()).failed, 1);
    assert_eq!(read_map_state(&conn, win), MapState::UNMAPPED);
    assert!(
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_PID,
            AtomEnum::CARDINAL,
            &[pid]
        )
        .is_ok_and(|c| c.check().is_ok())
    );
    let mut unknown = entry.clone();
    unknown.pid = 0;
    unknown.process_start_time = 0;
    assert_eq!(replay(unknown).failed, 1);
    assert_eq!(read_map_state(&conn, win), MapState::UNMAPPED);

    // A competing WM accepts MapRequest without actually mapping the client.
    assert_eq!(replay(entry.clone()).failed, 1);
    let token = [1, 2, 3, 4];
    assert!(
        conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms._AEROGRID_WINDOW_LIFETIME,
            AtomEnum::CARDINAL,
            &token
        )
        .is_ok_and(|c| c.check().is_ok())
    );
    let entry = aero_platform::RecoveryEntry {
        hide_method: aero_platform::HideMethod::X11UnmapMarked(token),
        ..entry
    };
    let redirect = |mask| {
        let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
        assert!(
            conn.change_window_attributes(root, &attrs)
                .is_ok_and(|c| c.check().is_ok())
        );
    };
    redirect(EventMask::SUBSTRUCTURE_REDIRECT);
    assert_eq!(replay(entry.clone()).failed, 1);
    assert_eq!(read_map_state(&conn, win), MapState::UNMAPPED);
    redirect(EventMask::NO_EVENT);
    assert_eq!(replay(entry.clone()).restored, 1);
    assert_eq!(observed_visibility(&conn, &atoms, win), Some(true));
    assert!(conn.destroy_window(win).is_ok_and(|c| c.check().is_ok()));
    assert_eq!(replay(entry), aero_platform::RestoreSummary::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_populated_gap_reload_and_invalid_config_rollback() {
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
    let windows = ["First", "Second"].map(|name| {
        create_test_window(
            &conn,
            root,
            &atoms,
            name,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    });
    let frames = || windows.map(|w| read_geom(&conn, w));
    let visible = || {
        windows
            .iter()
            .all(|&w| observed_visibility(&conn, &atoms, w) == Some(true))
    };
    let timeout = Duration::from_secs(3);
    let default = [(0, 0, 960, 1080), (960, 0, 960, 1080)];
    assert!(poll_until(timeout, || visible() && frames() == default).await);
    let reload = |text| {
        assert!(std::fs::write(&cfg, text).is_ok());
        ipc_cmd(&sock, &["reload-config"])
    };
    let answer = reload(
        "config-version = 2\n[gaps]\ninner.horizontal = 12\ninner.vertical = 20\nouter.left = 10\nouter.right = 30\nouter.top = 16\nouter.bottom = 24\n",
    );
    assert_eq!(answer.exit_code, 0, "{}", answer.stderr);
    let horizontal = [(10, 16, 934, 1040), (956, 16, 934, 1040)];
    assert!(
        poll_until(timeout, || visible() && frames() == horizontal).await,
        "{:?}",
        frames()
    );
    assert_eq!(ipc_cmd(&sock, &["layout", "v_tiles"]).exit_code, 0);
    let vertical = [(10, 16, 1880, 510), (10, 546, 1880, 510)];
    assert!(
        poll_until(timeout, || visible() && frames() == vertical).await,
        "{:?}",
        frames()
    );
    let rejected = reload("[gaps]\ninner.horizontal = [");
    assert_eq!(rejected.exit_code, 2);
    assert!(rejected.stdout.contains("TOML"), "{}", rejected.stdout);
    // Force a new solve so stale on-screen geometry cannot conceal a bad rollback.
    assert_eq!(ipc_cmd(&sock, &["layout", "h_tiles"]).exit_code, 0);
    assert!(
        poll_until(timeout, || visible() && frames() == horizontal).await,
        "{:?}",
        frames()
    );
    assert_eq!(reload("config-version = 2\n").exit_code, 0);
    assert!(poll_until(timeout, || visible() && frames() == default).await);
    daemon.send_sigterm();
    assert!(poll_until(timeout, || daemon.try_wait().is_some_and(|s| s.success())).await);
    assert!(visible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_fullscreen_recovers_after_first_wal_write_collision() {
    first_write_collision().await;
    delayed_publication::fullscreen_and_churn().await;
}

async fn first_write_collision() {
    use std::os::unix::fs::DirBuilderExt;
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let root = conn.setup().roots[screen].root;
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let win = create_test_window(
        &conn,
        root,
        &atoms,
        "Editor",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    let timeout = Duration::from_secs(3);
    assert!(poll_until(timeout, || read_input_focus(&conn) == win).await);
    assert_eq!(
        ipc_cmd(&sock, &["macos-native-fullscreen", "on"]).exit_code,
        0
    );
    let fullscreen = || {
        has_state_atom(&conn, &atoms, win, atoms._NET_WM_STATE_FULLSCREEN)
            && read_geom(&conn, win) == (0, 0, 1920, 1080)
    };
    assert!(poll_until(timeout, fullscreen).await);
    let collision = wal.with_file_name(format!(".recovery.json.tmp.{}.1", daemon.pid()));
    assert!(
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(tmp.path().join("state"))
            .is_ok()
    );
    assert!(std::fs::write(&collision, b"reserved").is_ok());
    for turn in 0..4 {
        assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
        assert!(
            poll_until(timeout, || observed_visibility(&conn, &atoms, win)
                == Some(false)
                && journal_matches_hidden(&wal, daemon.pid(), &[win]))
            .await,
            "turn={turn} map={:?} wal={:?} trace={:?}",
            read_map_state(&conn, win),
            aero_daemon::wal::read_and_verify_wal(&wal),
            hide_trace(&sock, "Editor")
        );
        if turn == 0 {
            let trace = hide_trace(&sock, "Editor");
            if scheduler_diagnostic() {
                let row = trace
                    .lines()
                    .find(|line| {
                        line.contains(" sched=complete ") && line.contains("hide_dispatch=Some(")
                    })
                    .unwrap_or_else(|| panic!("missing completed scheduler bracket: {trace}"));
                println!("{row}");
            } else {
                assert!(!trace.contains(" sched="));
            }
            assert!(
                (trace.contains("hide_result=unmapped")
                    || trace.contains("hide_result=already-hidden"))
                    && trace.contains("x11_last_wal_error:")
                    && trace
                        .lines()
                        .any(|l| l.contains("renamed=None") && l.contains("write_error"))
                    && trace.lines().any(|l| l.contains("queue=Some(")
                        && l.contains("renamed=Some((")
                        && l.contains("true))")
                        && l.contains("\"ack\"")
                        && l.contains("hide_dispatch=Some(")),
                "{trace}"
            );
        }
        assert_eq!(ipc_cmd(&sock, &["workspace", "1"]).exit_code, 0);
        assert_eq!(
            ipc_cmd(&sock, &["move-mouse", "monitor-force-center"]).exit_code,
            0
        );
        assert!(
            poll_until(timeout, || observed_visibility(&conn, &atoms, win)
                == Some(true)
                && fullscreen()
                && journal_matches_hidden(&wal, daemon.pid(), &[]))
            .await
        );
    }
    assert_eq!(
        std::fs::read(&collision).ok().as_deref(),
        Some(b"reserved".as_slice())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_crash_after_failed_prune_preserves_adopted_client() {
    use notify::{RecursiveMode, Watcher};
    use std::os::unix::process::ExitStatusExt;
    let xvfb = XvfbSession::start(1920, 1080).await;
    let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let (conn, screen) =
        RustConnection::connect(Some(&xvfb.display)).unwrap_or_else(|e| panic!("{e}"));
    let atoms = intern_all_atoms(&conn).unwrap_or_else(|e| panic!("{e}"));
    let create = |name| {
        create_test_window(
            &conn,
            conn.setup().roots[screen].root,
            &atoms,
            name,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    };
    let wins = [create("Existing A"), create("Existing B")];
    assert!(
        wins.iter()
            .all(|&w| read_map_state(&conn, w) == MapState::VIEWABLE)
    );
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let visible = || {
        wins.iter()
            .all(|&w| observed_visibility(&conn, &atoms, w) == Some(true))
            && read_geom(&conn, wins[0]) == (0, 0, 960, 1080)
            && read_geom(&conn, wins[1]) == (960, 0, 960, 1080)
    };
    let timeout = Duration::from_secs(3);
    assert!(poll_until(timeout, visible).await);
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(timeout, || wins
            .iter()
            .all(|&w| observed_visibility(&conn, &atoms, w) == Some(false))
            && journal_matches_hidden(&wal, daemon.pid(), &wins))
        .await
    );
    let third = wal.with_file_name(format!(".recovery.json.tmp.{}.3", daemon.pid()));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok_and(|e| e.kind.is_create() && e.paths.contains(&third)) {
            let _ = tx.try_send(());
        }
    })
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        watcher
            .watch(&tmp.path().join("state"), RecursiveMode::NonRecursive)
            .is_ok()
    );
    let reserved = wal.with_file_name(format!(".recovery.json.tmp.{}.2", daemon.pid()));
    assert!(std::fs::write(&reserved, b"reserved").is_ok());
    assert_eq!(ipc_cmd(&sock, &["workspace", "1"]).exit_code, 0);
    // Two native receipts produce two serialized prunes. Observe the third
    // temporary file and its one-entry journal: the second exclusive create
    // collided, and the next prune retained that client's recovery record.
    assert!(rx.recv_timeout(timeout).is_ok());
    assert!(
        poll_until(timeout, || visible()
            && wins.iter().any(|&w| journal_matches_hidden(
                &wal,
                daemon.pid(),
                &[w]
            )))
        .await
    );
    assert_eq!(
        std::fs::read(&reserved).as_deref().ok(),
        Some(&b"reserved"[..])
    );
    let mask = EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
    let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
    for win in wins {
        assert!(
            conn.change_window_attributes(win, &attrs)
                .is_ok_and(|c| c.check().is_ok())
        );
    }
    drain_switch_events(&conn);
    assert!(daemon.child.kill().is_ok());
    assert_eq!(daemon.child.wait().ok().and_then(|s| s.signal()), Some(9));
    assert!(
        poll_until(Duration::from_secs(4), || matches!(
            wal.try_exists(),
            Ok(false)
        ) && visible())
        .await
    );
    assert_controls_untouched(
        &conn,
        &atoms,
        &[(wins[0], (0, 0, 960, 1080)), (wins[1], (960, 0, 960, 1080))],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_crash_before_remap_preserves_control() {
    use std::os::unix::process::ExitStatusExt;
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
    let create = |name| {
        create_test_window(
            &conn,
            root,
            &atoms,
            name,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    };
    let tile = create("Tile");
    let visible = |w| {
        observed_visibility(&conn, &atoms, w) == Some(true)
            && read_geom(&conn, w) == (0, 0, 1920, 1080)
    };
    let timeout = Duration::from_secs(3);
    assert!(poll_until(timeout, || visible(tile)).await);
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(timeout, || observed_visibility(&conn, &atoms, tile)
            == Some(false)
            && journal_matches_hidden(&wal, daemon.pid(), &[tile]))
        .await
    );
    let control = create("Control");
    assert!(poll_until(timeout, || visible(control)).await);
    let mask = EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
    let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
    assert!(
        conn.change_window_attributes(control, &attrs)
            .is_ok_and(|c| c.check().is_ok())
    );
    // This client remains able to query the server while the WM cannot map.
    assert!(conn.grab_server().is_ok_and(|c| c.check().is_ok()));
    drain_switch_events(&conn);
    assert_eq!(ipc_cmd(&sock, &["workspace", "1"]).exit_code, 0);
    // The new hide in the journal proves the coordinator staged the show.
    assert!(
        poll_until(timeout, || journal_matches_hidden(
            &wal,
            daemon.pid(),
            &[tile, control]
        ))
        .await
    );
    assert_eq!(read_map_state(&conn, tile), MapState::UNMAPPED);
    assert!(visible(control));
    assert!(daemon.child.kill().is_ok());
    assert_eq!(daemon.child.wait().ok().and_then(|s| s.signal()), Some(9));
    assert!(journal_matches_hidden(&wal, daemon.pid(), &[tile, control]));
    assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
    assert!(
        poll_until(Duration::from_secs(4), || matches!(
            wal.try_exists(),
            Ok(false)
        ) && visible(tile)
            && visible(control))
        .await
    );
    assert_control_untouched(&conn, &atoms, control);
}

fn hide_trace(sock: &Path, title: &str) -> String {
    let mut config = IpcClientConfig::new(sock.to_owned());
    config.io_timeout = Duration::from_millis(500);
    let client = IpcClient::new(config);
    let query = |args: &[&str]| {
        client.send_request(&ClientRequest::new(
            args.iter().map(|s| (*s).to_owned()).collect(),
            String::new(),
            None,
            None,
        ))
    };
    let Ok(result) = query(&[
        "list-windows",
        "--all",
        "--format",
        "%{window-id} %{window-title}",
    ]) else {
        return format!("list unavailable for {title}");
    };
    let Some((id, _)) = result
        .stdout
        .lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(_, t)| *t == title)
    else {
        return format!("missing {title}");
    };
    let Ok(result) = query(&["debug-windows", "--window-id", id]) else {
        return format!("debug unavailable for {title}");
    };
    result
        .stdout
        .lines()
        .filter(|l| l.starts_with("x11_"))
        .take(10)
        .collect::<Vec<_>>()
        .join("\n")
}

fn pair_evidence(conn: &RustConnection, sock: &Path, wal: &Path, a: Window, b: Window) -> String {
    let maps = [a, b].map(|w| {
        conn.get_window_attributes(w)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.map_state)
    });
    let journal = aero_daemon::wal::read_and_verify_wal(wal);
    let traces = ["WinA", "WinB"].map(|title| hide_trace(sock, title));
    format!("maps={maps:?} journal={journal:?} traces={traces:?}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l5_x11_workspace_churn_then_watchdog_restores_only_hidden_tiles() {
    use std::os::unix::process::ExitStatusExt;

    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_test_config(tmp.path());
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;
    let Ok((conn, screen)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };
    let create = |name| {
        create_test_window(
            &conn,
            root,
            &atoms,
            name,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    };
    let matches_state = |win, visible| observed_visibility(&conn, &atoms, win) == Some(visible);
    let tiles = [create("Left"), create("Right")];
    let split_evenly = || {
        read_geom(&conn, tiles[0]) == (0, 0, 960, 1080)
            && read_geom(&conn, tiles[1]) == (960, 0, 960, 1080)
    };
    let timeout = Duration::from_secs(3);
    assert!(poll_until(timeout, split_evenly).await);
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    assert!(poll_until(timeout, || tiles.iter().all(|&w| matches_state(w, false))).await);
    let control = create("Control");
    let full = || read_geom(&conn, control) == (0, 0, 1920, 1080);
    assert!(poll_until(timeout, || full() && matches_state(control, true)).await);

    let mut complete = churn_completion(daemon.pid());
    let mut turn = 0_u64;
    // Phase 1 can include both workspaces. Wait for the exact post-prune set.
    loop {
        let show_tiles = turn.is_multiple_of(2);
        let workspace = if show_tiles { "1" } else { "2" };
        let hidden = if show_tiles {
            std::slice::from_ref(&control)
        } else {
            &tiles
        };
        assert_eq!(ipc_cmd(&sock, &["workspace", workspace]).exit_code, 0);
        assert!(
            poll_until(timeout, || {
                tiles.iter().all(|&w| matches_state(w, show_tiles))
                    && matches_state(control, !show_tiles)
                    && split_evenly()
                    && full()
                    && journal_matches_hidden(&wal, daemon.pid(), hidden)
            })
            .await,
            "turn {turn}: expected hidden={hidden:?}, tiles={:?}, control={:?}, split={}, full={}, journal={:?}, traces={:?}",
            tiles.map(|w| observed_visibility(&conn, &atoms, w)),
            observed_visibility(&conn, &atoms, control),
            split_evenly(),
            full(),
            aero_daemon::wal::read_and_verify_wal(&wal),
            ["Left", "Right", "Control"].map(|title| hide_trace(&sock, title))
        );
        drain_switch_events(&conn);
        turn += 1;
        if !show_tiles && complete(turn) {
            break;
        }
    }

    // Synchronize with X before discarding notifications from prior switches.
    let mask = EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
    let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
    assert!(
        conn.change_window_attributes(control, &attrs)
            .is_ok_and(|c| c.check().is_ok())
    );
    drain_switch_events(&conn);
    assert!(daemon.child.kill().is_ok());
    assert_eq!(daemon.child.wait().ok().and_then(|s| s.signal()), Some(9));
    assert!(
        poll_until(Duration::from_secs(4), || {
            matches!(wal.try_exists(), Ok(false))
                && tiles.iter().all(|&w| matches_state(w, true))
                && matches_state(control, true)
                && split_evenly()
                && full()
        })
        .await
    );
    assert_control_untouched(&conn, &atoms, control);
}

fn assert_control_untouched(conn: &RustConnection, atoms: &X11Atoms, control: Window) {
    assert_controls_untouched(conn, atoms, &[(control, (0, 0, 1920, 1080))]);
}

type ControlFrame = (Window, (i16, i16, u16, u16));

fn assert_controls_untouched(conn: &RustConnection, atoms: &X11Atoms, controls: &[ControlFrame]) {
    let frame = |w| {
        controls
            .iter()
            .find(|(id, _)| *id == w)
            .map(|(_, rect)| *rect)
    };
    loop {
        match conn.poll_for_event() {
            Ok(None) => break,
            Ok(Some(Event::UnmapNotify(e))) => assert!(frame(e.window).is_none()),
            Ok(Some(Event::PropertyNotify(e))) if frame(e.window).is_some() => {
                assert!(![atoms.WM_STATE, atoms._NET_WM_STATE].contains(&e.atom));
            }
            Ok(Some(Event::ConfigureNotify(e))) if frame(e.window).is_some() => {
                assert_eq!(Some((e.x, e.y, e.width, e.height)), frame(e.window));
            }
            Ok(Some(_)) => {}
            Err(err) => panic!("lost control observations: {err}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l5_x11_sigkill_watchdog_crash_recovery_and_icccm_replace_yield() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock1 = tmp.path().join("run1").join("s.sock");
    let wal1 = tmp.path().join("state1").join("recovery.json");
    let cfg = write_test_config(tmp.path());

    // 1. Spawn real aerogrid-daemon WITH Layer-2 `--watchdog` enabled!
    let mut daemon1 = spawn_aerogrid_daemon(&xvfb.display, &sock1, &wal1, &cfg, &[]);
    wait_for_socket(&sock1).await;

    let Ok((conn, screen_num)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };

    let win = create_test_window(
        &conn,
        root,
        &atoms,
        "CrashTarget",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            ipc_cmd(&sock1, &["list-windows", "--all"])
                .stdout
                .contains("CrashTarget")
        })
        .await
    );

    // Hide CrashTarget by switching to workspace 2.
    assert_eq!(ipc_cmd(&sock1, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win) == MapState::UNMAPPED && has_hidden_atom(&conn, &atoms, win)
        })
        .await
    );

    // SIGKILL (`kill -9`) aerogrid-daemon! Layer-2 `--watchdog` MUST detect EOF + acquire s.lock +
    // verify BLAKE3 WAL + remap CrashTarget back to VIEWABLE + NormalState + remove consumed WAL!
    daemon1.kill_sigkill();
    assert!(
        poll_until(Duration::from_secs(4), || {
            read_map_state(&conn, win) == MapState::VIEWABLE
                && read_wm_state_code(&conn, &atoms, win) == Some(WM_STATE_NORMAL)
                && !has_hidden_atom(&conn, &atoms, win)
                && !wal1.exists()
        })
        .await,
        "Layer-2 --watchdog MUST recover hidden window to VIEWABLE + NormalState after SIGKILL and prune WAL!"
    );

    // 2. ICCCM `--replace`: Instance A holds WM_S0 & hides `win`; Instance B runs `--replace` ->
    //    Instance A yields on SelectionClear (remapping `win`) and Instance B takes over WM_S0!
    let sock_a = tmp.path().join("run_a").join("s.sock");
    let wal_a = tmp.path().join("state_a").join("recovery.json");
    let mut daemon_a =
        spawn_aerogrid_daemon(&xvfb.display, &sock_a, &wal_a, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock_a).await;
    assert_eq!(ipc_cmd(&sock_a, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win) == MapState::UNMAPPED
        })
        .await
    );

    let sock_b = tmp.path().join("run_b").join("s.sock");
    let wal_b = tmp.path().join("state_b").join("recovery.json");
    let mut daemon_b = spawn_aerogrid_daemon(
        &xvfb.display,
        &sock_b,
        &wal_b,
        &cfg,
        &["--replace", "--no-watchdog"],
    );
    wait_for_socket(&sock_b).await;

    // Instance A exited cleanly on SelectionClear AND Instance B adopted `win`!
    assert!(
        poll_until(Duration::from_secs(3), || daemon_a
            .try_wait()
            .is_some_and(|s| s.success()))
        .await,
        "old WM must exit cleanly on SelectionClear during --replace"
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win) == MapState::VIEWABLE
        })
        .await,
        "new --replace WM must leave/remap window visible on active workspace"
    );
    // Clean up Instance B.
    daemon_b.send_sigterm();
    assert!(
        poll_until(Duration::from_secs(3), || daemon_b.try_wait().is_some()).await,
        "Instance B must exit cleanly after SIGTERM"
    );
}

fn write_ffm_test_config(dir: &Path, enabled: bool) -> PathBuf {
    let cfg = dir.join("aerogrid-ffm.toml");
    let toml = format!(
        r"
config-version = 2
[focus-follows-mouse]
enabled = {enabled}

[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'
"
    );
    assert!(std::fs::write(&cfg, toml).is_ok());
    cfg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn l5_x11_click_focus_floating_toggle_late_dock_gtk_fullscreen_ffm_and_duplicate_guard() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock = tmp.path().join("run").join("s.sock");
    let wal = tmp.path().join("state").join("recovery.json");
    // The XTEST motion preceding Button1 must not focus the target by itself.
    let cfg = write_ffm_test_config(tmp.path(), false);

    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;

    let Ok((conn, screen_num)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };

    let win_a = create_test_window(
        &conn,
        root,
        &atoms,
        "WinA",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    let win_b = create_test_window(
        &conn,
        root,
        &atoms,
        "WinB",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    let focused = |win, title: &str| {
        read_input_focus(&conn) == win
            && read_net_active_window(&conn, root, &atoms) == Some(win)
            && ipc_cmd(&sock, &["list-windows", "--focused"])
                .stdout
                .contains(title)
    };
    // ShowAndMove can expose the split before HideAndFocus transfers focus to WinB
    // and installs WinA's passive Button1 grab. A click on still-focused WinA is a no-op.
    assert!(
        poll_until(Duration::from_secs(4), || {
            read_geom(&conn, win_a) == (0, 0, 960, 1080)
                && read_geom(&conn, win_b) == (960, 0, 960, 1080)
                && focused(win_b, "WinB")
        })
        .await,
        "expected initial 50/50 split with WinB focused: WinA={:?}, WinB={:?}, focus={:#x}, active={:?}",
        read_geom(&conn, win_a),
        read_geom(&conn, win_b),
        read_input_focus(&conn),
        read_net_active_window(&conn, root, &atoms)
    );

    // 1. Click-to-focus (`C3`): clicking unfocused WinA & WinB MUST move X11 input focus AND
    //    `_NET_ACTIVE_WINDOW` AND Brain focus!
    inject_xtest_click(&conn, root, 200, 300);
    assert!(
        poll_until(Duration::from_secs(3), || focused(win_a, "WinA")).await,
        "clicking WinA must transfer X11 input focus (got focus=0x{:x}, active={:?})",
        read_input_focus(&conn),
        read_net_active_window(&conn, root, &atoms)
    );
    inject_xtest_click(&conn, root, 1200, 300);
    assert!(
        poll_until(Duration::from_secs(3), || focused(win_b, "WinB")).await,
        "clicking WinB must transfer X11 input focus (got focus=0x{:x}, active={:?})",
        read_input_focus(&conn),
        read_net_active_window(&conn, root, &atoms)
    );

    // 2. Late-strut dock (`H7`): map dock BEFORE setting `_NET_WM_STRUT_PARTIAL`!
    let Ok(late_dock) = conn.generate_id() else {
        panic!("generate_id failed");
    };
    assert!(
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            late_dock,
            root,
            0,
            0,
            1920,
            40,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .is_ok()
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        late_dock,
        atoms._NET_WM_WINDOW_TYPE,
        AtomEnum::ATOM,
        &[atoms._NET_WM_WINDOW_TYPE_DOCK],
    );
    let _ = conn.map_window(late_dock);
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(2), || {
            read_map_state(&conn, late_dock) == MapState::VIEWABLE
        })
        .await,
        "late_dock must map cleanly before strut property is attached"
    );
    // Now set the strut AFTER map -> WM must still observe PropertyNotify and relayout!
    let strut = [0u32, 0, 40, 0, 0, 0, 0, 0, 0, 1919, 0, 0];
    let _ = conn.change_property32(
        PropMode::REPLACE,
        late_dock,
        atoms._NET_WM_STRUT_PARTIAL,
        AtomEnum::CARDINAL,
        &strut,
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_a) == (0, 40, 960, 1040)
                && read_geom(&conn, win_b) == (960, 40, 960, 1040)
        })
        .await,
        "late-strut dock must carve 40px top strut: WinA={:?}, WinB={:?}",
        read_geom(&conn, win_a),
        read_geom(&conn, win_b)
    );

    // 3. Dynamic `_GTK_FRAME_EXTENTS` update (`M3`): WinB expands immediately around visible rect!
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win_b,
        atoms._GTK_FRAME_EXTENTS,
        AtomEnum::CARDINAL,
        &[15u32, 15, 10, 20],
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_b) == (945, 30, 990, 1070)
        })
        .await,
        "dynamic _GTK_FRAME_EXTENTS must expand WinB outer rect immediately: {:?}",
        read_geom(&conn, win_b)
    );

    // 4. Runtime `layout floating` -> `ConfigureRequest` honored; `layout tiling` -> rejected (`H4`).
    inject_xtest_click(&conn, root, 200, 300);
    assert!(poll_until(Duration::from_secs(2), || focused(win_a, "WinA")).await);
    assert_eq!(ipc_cmd(&sock, &["layout", "floating"]).exit_code, 0);
    // Allow Brain's updated `is_floating = true` ShowAndMove op to settle on X11Worker.
    assert!(
        poll_until(Duration::from_secs(2), || {
            read_geom(&conn, win_b) == (-15, 30, 1950, 1070)
        })
        .await,
        "WinB should expand to full work area while WinA floats: {:?}",
        read_geom(&conn, win_b)
    );
    let _ = conn.configure_window(
        win_a,
        &ConfigureWindowAux::new()
            .x(120)
            .y(140)
            .width(500)
            .height(350),
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(2), || {
            read_geom(&conn, win_a) == (120, 140, 500, 350)
        })
        .await,
        "floating WinA ConfigureRequest must be honored: {:?}",
        read_geom(&conn, win_a)
    );
    // Drive a synchronous Brain IPC round-trip and confirm Brain did NOT snap floating WinA back.
    assert_eq!(ipc_cmd(&sock, &["list-windows", "--all"]).exit_code, 0);
    assert_eq!(
        read_geom(&conn, win_a),
        (120, 140, 500, 350),
        "Brain must NOT snap floating WinA back to its old rect"
    );

    // Switch WinA back to tiling -> appends to root `[WinB, WinA]` so WinA takes the right tile
    // `(960, 40, 960, 1040)` and rejects hostile ConfigureRequests!
    assert_eq!(ipc_cmd(&sock, &["layout", "tiling"]).exit_code, 0);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_a) == (960, 40, 960, 1040)
        })
        .await,
        "WinA must return to tiled geometry: {:?}",
        read_geom(&conn, win_a)
    );
    while conn.poll_for_event().ok().flatten().is_some() {}
    let _ = conn.configure_window(
        win_a,
        &ConfigureWindowAux::new()
            .x(100)
            .y(100)
            .width(300)
            .height(300),
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(2), || {
            while let Ok(Some(ev)) = conn.poll_for_event() {
                if !ev.server_generated()
                    && let Event::ConfigureNotify(cn) = ev
                    && cn.window == win_a
                    && cn.x == 960
                    && cn.y == 40
                {
                    return true;
                }
            }
            false
        })
        .await,
        "re-tiled WinA must receive synthetic ConfigureNotify rejecting hostile ConfigureRequest"
    );
    assert_eq!(
        read_geom(&conn, win_a),
        (960, 40, 960, 1040),
        "re-tiled WinA must reject hostile ConfigureRequest"
    );

    // 5. `_NET_WM_STATE_FULLSCREEN` ClientMessage resizes to full monitor rect (0,0,1920,1080)
    //    and restores cleanly on exit (`M2`).
    let enter_fs = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win_a,
        type_: atoms._NET_WM_STATE,
        data: ClientMessageData::from([1u32, atoms._NET_WM_STATE_FULLSCREEN, 0, 1, 0]),
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        enter_fs,
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_a) == (0, 0, 1920, 1080)
                && has_state_atom(&conn, &atoms, win_a, atoms._NET_WM_STATE_FULLSCREEN)
        })
        .await,
        "_NET_WM_STATE_FULLSCREEN must resize WinA to full monitor rect: {:?}",
        read_geom(&conn, win_a)
    );
    let exit_fs = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win_a,
        type_: atoms._NET_WM_STATE,
        data: ClientMessageData::from([0u32, atoms._NET_WM_STATE_FULLSCREEN, 0, 1, 0]),
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        exit_fs,
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_a) == (960, 40, 960, 1040)
                && !has_state_atom(&conn, &atoms, win_a, atoms._NET_WM_STATE_FULLSCREEN)
        })
        .await,
        "exiting _NET_WM_STATE_FULLSCREEN must restore tiled rect: {:?}",
        read_geom(&conn, win_a)
    );

    // 6. `move-mouse` + real `EnterNotify` FFM (`H6`): no_operation() bump lets subsequent user
    //    mouse movement into WinB (left tile, x=0..960) fire FFM cleanly once the 120ms layout
    //    FFM cooldown elapses!
    write_ffm_test_config(tmp.path(), true);
    assert_eq!(ipc_cmd(&sock, &["reload-config"]).exit_code, 0);
    assert_eq!(
        ipc_cmd(&sock, &["move-mouse", "window-force-center"]).exit_code,
        0
    );
    assert!(
        poll_until(Duration::from_secs(2), || {
            conn.query_pointer(root)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|p| p.root_x >= 960 && p.root_y >= 40)
        })
        .await,
        "move-mouse must warp pointer onto WinA (right tile)"
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            // Re-enter WinB from WinA so X11 generates a fresh `EnterNotify(win_b)` once the
            // 120ms layout FFM cooldown elapses (`H6`).
            inject_xtest_motion(&conn, root, 1200, 500);
            inject_xtest_motion(&conn, root, 300, 500);
            focused(win_b, "WinB")
        })
        .await,
        "FFM must transfer focus to WinB after move-mouse cooldown (focus=0x{:x})",
        read_input_focus(&conn)
    );

    // 7. Hidden `MapRequest` isolation (`H4`) + Duplicate daemon launch guard (`C2`):
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win_a) == MapState::UNMAPPED
                && read_map_state(&conn, win_b) == MapState::UNMAPPED
                && journal_matches_hidden(&wal, daemon.pid(), &[win_a, win_b])
        })
        .await,
        "before hidden MapRequest: {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );
    // Unsolicited `map_window` on hidden WinB must NOT leak it onscreen; instead sets DEMANDS_ATTENTION!
    let _ = conn.map_window(win_b);
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(2), || {
            has_state_atom(&conn, &atoms, win_b, atoms._NET_WM_STATE_DEMANDS_ATTENTION)
        })
        .await,
        "hidden MapRequest must flag _NET_WM_STATE_DEMANDS_ATTENTION: {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );
    assert_eq!(
        read_map_state(&conn, win_b),
        MapState::UNMAPPED,
        "hidden MapRequest must NOT map WinB onto active workspace: {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );

    // Spawning a duplicate aerogrid-daemon pointing at the live socket + WAL MUST fail exit 2
    // WITHOUT disturbing Daemon #1's hidden windows!
    let dup_out = Command::new(env!("CARGO_BIN_EXE_aerogrid-daemon"))
        .args([
            "--backend",
            "x11",
            "--display",
            &xvfb.display,
            "--socket",
            sock.to_str().unwrap_or_default(),
            "--wal-path",
            wal.to_str().unwrap_or_default(),
            "--config-path",
            cfg.to_str().unwrap_or_default(),
            "--no-watchdog",
        ])
        .output();
    assert!(
        dup_out.as_ref().is_ok_and(|o| o.status.code() == Some(2)),
        "duplicate daemon must exit 2: {dup_out:?}"
    );
    assert_eq!(ipc_cmd(&sock, &["list-windows", "--all"]).exit_code, 0);
    assert_eq!(
        read_map_state(&conn, win_a),
        MapState::UNMAPPED,
        "duplicate daemon MUST NOT unhide live daemon's WinA!"
    );
    assert_eq!(
        read_map_state(&conn, win_b),
        MapState::UNMAPPED,
        "duplicate daemon MUST NOT unhide live daemon's WinB!"
    );

    // 8. Clean SIGTERM restores both hidden windows AND deletes `recovery.json` (`C2`).
    daemon.send_sigterm();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win_a) == MapState::VIEWABLE
                && read_map_state(&conn, win_b) == MapState::VIEWABLE
                && daemon.try_wait().is_some()
                && !wal.exists()
        })
        .await,
        "SIGTERM must remap all hidden windows and remove recovery.json"
    );
}

#[test]
fn l5_linux_binary_has_zero_libxcb_and_libxkbcommon_dynamic_links() {
    let bin = env!("CARGO_BIN_EXE_aerogrid-daemon");
    let output = match Command::new("readelf").args(["-d", bin]).output() {
        Ok(o) => o,
        Err(err) => panic!("failed to invoke readelf -d on '{bin}': {err}"),
    };
    assert!(output.status.success(), "readelf failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for forbidden in ["libxcb", "libxkbcommon"] {
        assert!(
            !stdout.contains(forbidden),
            "aerogrid-daemon binary MUST NOT dynamically link '{forbidden}' (TDD.md §8.1, AGENTS.md §4):\n{stdout}"
        );
    }
}

fn read_cardinal_vec(conn: &RustConnection, win: Window, atom: u32) -> Option<Vec<u32>> {
    let reply = conn
        .get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    if reply.type_ == x11rb::NONE {
        return None;
    }
    Some(reply.value32()?.collect())
}

fn read_atom_vec(conn: &RustConnection, win: Window, atom: u32) -> Option<Vec<u32>> {
    let reply = conn
        .get_property(false, win, atom, AtomEnum::ATOM, 0, 256)
        .ok()?
        .reply()
        .ok()?;
    if reply.type_ == x11rb::NONE {
        return None;
    }
    Some(reply.value32()?.collect())
}

fn read_desktop_names(conn: &RustConnection, root: Window, atoms: &X11Atoms) -> Vec<String> {
    let Some(reply) = conn
        .get_property(
            false,
            root,
            atoms._NET_DESKTOP_NAMES,
            atoms.UTF8_STRING,
            0,
            4096,
        )
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return Vec::new();
    };
    reply
        .value
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

fn send_root_client_message(
    conn: &RustConnection,
    root: Window,
    target_win: Window,
    msg_type: u32,
    data: [u32; 5],
) {
    let ev = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: target_win,
        type_: msg_type,
        data: ClientMessageData::from(data),
    };
    assert!(
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        )
        .is_ok_and(|c| c.check().is_ok())
    );
}

fn write_ewmh_test_config(dir: &Path) -> PathBuf {
    let cfg = dir.join("aerogrid-ewmh.toml");
    let toml = r"
config-version = 2
persistent-workspaces = ['1', '2', '3']
[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'
alt-3 = 'workspace 3'
";
    assert!(std::fs::write(&cfg, toml).is_ok());
    cfg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn l5_x11_ewmh_desktops_workarea_pagers_fullscreen_and_minimize_lifecycle() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock = tmp.path().join("run").join("s.sock");
    let wal = tmp.path().join("state").join("recovery.json");
    let cfg = write_ewmh_test_config(tmp.path());

    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;

    let Ok((conn, screen_num)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };

    // 1. Single-monitor dock + EWMH desktop properties + 4*N `_NET_WORKAREA` (`H1`, `M4`).
    let dock = create_top_dock(&conn, root, &atoms, 32, 1919);
    let win_a = create_test_window(
        &conn,
        root,
        &atoms,
        "WinA",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    let win_b = create_test_window(
        &conn,
        root,
        &atoms,
        "WinB",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    assert!(
        poll_until(Duration::from_secs(4), || {
            read_geom(&conn, win_a) == (0, 32, 960, 1048)
                && read_geom(&conn, win_b) == (960, 32, 960, 1048)
                && read_cardinal_vec(&conn, root, atoms._NET_NUMBER_OF_DESKTOPS) == Some(vec![3])
                && read_desktop_names(&conn, root, &atoms) == vec!["1", "2", "3"]
                && read_cardinal_vec(&conn, root, atoms._NET_CURRENT_DESKTOP) == Some(vec![0])
                && read_cardinal_vec(&conn, win_a, atoms._NET_WM_DESKTOP) == Some(vec![0])
                && read_cardinal_vec(&conn, root, atoms._NET_WORKAREA)
                    == Some(vec![
                        0, 32, 1920, 1048, 0, 32, 1920, 1048, 0, 32, 1920, 1048,
                    ])
        })
        .await,
        "single-monitor EWMH desktop & 4*N workarea mismatch: num={:?}, names={:?}, wa={:?}",
        read_cardinal_vec(&conn, root, atoms._NET_NUMBER_OF_DESKTOPS),
        read_desktop_names(&conn, root, &atoms),
        read_cardinal_vec(&conn, root, atoms._NET_WORKAREA)
    );
    let supported = read_atom_vec(&conn, root, atoms._NET_SUPPORTED).unwrap_or_default();
    for expected in [
        atoms._NET_NUMBER_OF_DESKTOPS,
        atoms._NET_DESKTOP_NAMES,
        atoms._NET_CURRENT_DESKTOP,
        atoms._NET_WM_DESKTOP,
        atoms._NET_WORKAREA,
        atoms._NET_CLOSE_WINDOW,
        atoms._NET_WM_MOVERESIZE,
    ] {
        assert!(
            supported.contains(&expected),
            "_NET_SUPPORTED missing required EWMH atom {expected}"
        );
    }

    // 2. Auto-hiding dock unmaps without destroying -> strut removed & workarea expands; re-mapping
    //    the dock restores the 32px strut & `_NET_WORKAREA` cleanly (`M1`, `M2`, `M4`).
    let _ = conn.unmap_window(dock);
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_a) == (0, 0, 960, 1080)
                && read_cardinal_vec(&conn, root, atoms._NET_WORKAREA)
                    == Some(vec![0, 0, 1920, 1080, 0, 0, 1920, 1080, 0, 0, 1920, 1080])
        })
        .await,
        "unmapping auto-hide dock must reclaim work area & update _NET_WORKAREA: geom={:?}, wa={:?}",
        read_geom(&conn, win_a),
        read_cardinal_vec(&conn, root, atoms._NET_WORKAREA)
    );
    let _ = conn.map_window(dock);
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_a) == (0, 32, 960, 1048)
                && read_cardinal_vec(&conn, root, atoms._NET_WORKAREA)
                    == Some(vec![
                        0, 32, 1920, 1048, 0, 32, 1920, 1048, 0, 32, 1920, 1048,
                    ])
        })
        .await,
        "re-mapping auto-hide dock must restore 32px top strut & _NET_WORKAREA: geom={:?}, wa={:?}",
        read_geom(&conn, win_a),
        read_cardinal_vec(&conn, root, atoms._NET_WORKAREA)
    );
    // Unmap dock again so subsequent fullscreen/tile coordinates use full (0, 0, 1920, 1080).
    let _ = conn.unmap_window(dock);
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_a) == (0, 0, 960, 1080)
        })
        .await
    );

    // 3. Pager `_NET_CURRENT_DESKTOP` switches workspace; `_NET_WM_DESKTOP` moves window + rejects sticky `0xFFFF_FFFF` (`H2`, `M4`).
    send_root_client_message(
        &conn,
        root,
        root,
        atoms._NET_CURRENT_DESKTOP,
        [1, 0, 0, 0, 0],
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_cardinal_vec(&conn, root, atoms._NET_CURRENT_DESKTOP) == Some(vec![1])
                && ipc_cmd(&sock, &["list-workspaces", "--focused"])
                    .stdout
                    .trim()
                    == "2"
        })
        .await,
        "pager _NET_CURRENT_DESKTOP=1 must switch to workspace 2: {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );
    send_root_client_message(
        &conn,
        root,
        root,
        atoms._NET_CURRENT_DESKTOP,
        [0, 0, 0, 0, 0],
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win_a) == MapState::VIEWABLE
                && read_map_state(&conn, win_b) == MapState::VIEWABLE
        })
        .await,
        "pager return: {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );
    // Real pager `_NET_WM_DESKTOP = 2` moves WinA to workspace "3" (`M4`)!
    send_root_client_message(&conn, root, win_a, atoms._NET_WM_DESKTOP, [2, 2, 0, 0, 0]);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_cardinal_vec(&conn, win_a, atoms._NET_WM_DESKTOP) == Some(vec![2])
                && read_map_state(&conn, win_a) == MapState::UNMAPPED
                && ipc_cmd(&sock, &["list-windows", "--workspace", "3"])
                    .stdout
                    .contains("WinA")
        })
        .await,
        "pager _NET_WM_DESKTOP=2 must move WinA to workspace 3 (`H2`, `M4`): {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );
    // Move WinA back to desktop 0 (workspace "1") and wait for it to remap in the right tile `[WinB, WinA]`.
    send_root_client_message(&conn, root, win_a, atoms._NET_WM_DESKTOP, [0, 2, 0, 0, 0]);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_cardinal_vec(&conn, win_a, atoms._NET_WM_DESKTOP) == Some(vec![0])
                && read_map_state(&conn, win_a) == MapState::VIEWABLE
                && read_geom(&conn, win_a) == (960, 0, 960, 1080)
        })
        .await,
        "pager _NET_WM_DESKTOP=0 must move WinA back to workspace 1 (`H2`, `M4`): {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );
    // Reject sticky `0xFFFF_FFFF` on WinA (synchronized via X11Worker `debug-windows` barrier, `M4`).
    send_root_client_message(
        &conn,
        root,
        win_a,
        atoms._NET_WM_DESKTOP,
        [0xFFFF_FFFF, 2, 0, 0, 0],
    );
    let _ = conn.get_input_focus().ok().and_then(|c| c.reply().ok());
    assert_eq!(ipc_cmd(&sock, &["debug-windows"]).exit_code, 0);
    assert_eq!(
        read_cardinal_vec(&conn, win_a, atoms._NET_WM_DESKTOP),
        Some(vec![0]),
        "sticky 0xFFFF_FFFF _NET_WM_DESKTOP must be rejected and re-asserted (`H2`, `M4`)"
    );

    // 4. `macos-native-fullscreen on` via CLI IPC -> hides across workspace switch with WAL (`C1`)!
    // WinA now occupies the right tile `(960, 0, 960, 1080)` after returning to workspace 1.
    inject_xtest_click(&conn, root, 1200, 300);
    assert!(poll_until(Duration::from_secs(2), || read_input_focus(&conn) == win_a).await);
    assert_eq!(
        ipc_cmd(&sock, &["macos-native-fullscreen", "on"]).exit_code,
        0
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_a) == (0, 0, 1920, 1080)
                && has_state_atom(&conn, &atoms, win_a, atoms._NET_WM_STATE_FULLSCREEN)
        })
        .await,
        "macos-native-fullscreen on must fullscreen WinA to (0,0,1920,1080)"
    );
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win_a) == MapState::UNMAPPED
                && has_hidden_atom(&conn, &atoms, win_a)
                && wal.exists()
        })
        .await,
        "X11 NativeFullscreen WinA MUST unmap + write WAL on workspace switch (`C1`): {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );
    assert_eq!(ipc_cmd(&sock, &["workspace", "1"]).exit_code, 0);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win_a) == MapState::VIEWABLE
                && read_geom(&conn, win_a) == (0, 0, 1920, 1080)
        })
        .await,
        "switching back must remap NativeFullscreen WinA to full monitor rect (`C1`): {}",
        pair_evidence(&conn, &sock, &wal, win_a, win_b)
    );
    assert_eq!(
        ipc_cmd(&sock, &["macos-native-fullscreen", "off"]).exit_code,
        0
    );
    // Exiting native fullscreen appends WinA back into root `[WinB, WinA]` (WinB left, WinA right).
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_b) == (0, 0, 960, 1080)
                && read_geom(&conn, win_a) == (960, 0, 960, 1080)
                && !has_state_atom(&conn, &atoms, win_a, atoms._NET_WM_STATE_FULLSCREEN)
        })
        .await,
        "exiting native fullscreen must re-tile [WinB, WinA]: WinB={:?}, WinA={:?}",
        read_geom(&conn, win_b),
        read_geom(&conn, win_a)
    );

    // 5. `macos-native-minimize` via CLI IPC -> UNMAPPED + IconicState + HIDDEN; then pager
    //    `_NET_ACTIVE_WINDOW(source==2)` unminimizes & focuses WinB (`C2`, `C3`)!
    inject_xtest_click(&conn, root, 200, 300);
    assert!(poll_until(Duration::from_secs(2), || read_input_focus(&conn) == win_b).await);
    assert_eq!(ipc_cmd(&sock, &["macos-native-minimize"]).exit_code, 0);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win_b) == MapState::UNMAPPED
                && read_wm_state_code(&conn, &atoms, win_b) == Some(WM_STATE_ICONIC)
                && has_hidden_atom(&conn, &atoms, win_b)
        })
        .await,
        "macos-native-minimize MUST unmap WinB with IconicState + _NET_WM_STATE_HIDDEN (`C2`)"
    );
    send_root_client_message(
        &conn,
        root,
        win_b,
        atoms._NET_ACTIVE_WINDOW,
        [2, 0, 0, 0, 0],
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_map_state(&conn, win_b) == MapState::VIEWABLE
                && read_wm_state_code(&conn, &atoms, win_b) == Some(WM_STATE_NORMAL)
                && !has_hidden_atom(&conn, &atoms, win_b)
                && read_input_focus(&conn) == win_b
                && read_net_active_window(&conn, root, &atoms) == Some(win_b)
        })
        .await,
        "pager _NET_ACTIVE_WINDOW(source=2) MUST unminimize & focus WinB (`C2`, `C3`)"
    );

    // 6. Pager `_NET_CLOSE_WINDOW` delivers `WM_DELETE_WINDOW` to WinB (`H2`).
    while conn.poll_for_event().ok().flatten().is_some() {}
    send_root_client_message(&conn, root, win_b, atoms._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    assert!(
        poll_until(Duration::from_secs(2), || {
            while let Ok(Some(ev)) = conn.poll_for_event() {
                if let Event::ClientMessage(cm) = ev
                    && cm.window == win_b
                    && cm.type_ == atoms.WM_PROTOCOLS
                    && cm.data.as_data32()[0] == atoms.WM_DELETE_WINDOW
                {
                    return true;
                }
            }
            false
        })
        .await,
        "_NET_CLOSE_WINDOW must deliver WM_DELETE_WINDOW to WinB (`H2`)"
    );

    // 7. Clean standalone SIGTERM deletes root EWMH properties (`H3`).
    daemon.send_sigterm();
    assert!(
        poll_until(Duration::from_secs(3), || daemon.try_wait().is_some()).await,
        "daemon must exit cleanly after SIGTERM"
    );
    assert_eq!(
        read_atom_vec(&conn, root, atoms._NET_SUPPORTED),
        None,
        "clean standalone shutdown MUST delete root _NET_SUPPORTED (`H3`)"
    );
    assert_eq!(
        read_cardinal_vec(&conn, root, atoms._NET_WORKAREA),
        None,
        "clean standalone shutdown MUST delete root _NET_WORKAREA (`H3`)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l5_x11_dual_monitor_deletes_net_workarea() {
    let xvfb = XvfbSession::start(3840, 1080).await;
    xvfb.configure_dual_monitors();

    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock = tmp.path().join("run").join("s.sock");
    let wal = tmp.path().join("state").join("recovery.json");
    let cfg = write_ewmh_test_config(tmp.path());

    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;

    let Ok((conn, screen_num)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };

    assert!(
        poll_until(Duration::from_secs(3), || {
            read_cardinal_vec(&conn, root, atoms._NET_NUMBER_OF_DESKTOPS) == Some(vec![3])
        })
        .await
    );
    assert_eq!(
        read_cardinal_vec(&conn, root, atoms._NET_WORKAREA),
        None,
        "multi-monitor setup MUST NOT publish _NET_WORKAREA (`H1`, i3 parity)"
    );
    let supported = read_atom_vec(&conn, root, atoms._NET_SUPPORTED).unwrap_or_default();
    assert!(
        !supported.contains(&atoms._NET_WORKAREA),
        "multi-monitor _NET_SUPPORTED MUST omit _NET_WORKAREA (`H1`)"
    );

    daemon.send_sigterm();
    assert!(poll_until(Duration::from_secs(3), || daemon.try_wait().is_some()).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l5_x11_net_wm_moveresize_drag_swap_resize_cancel_and_released_abort() {
    chrome_unspecified_button_swap().await;
    explicit_button_move_resize().await;
}

// Unlike IPC, a redirected ConfigureRequest follows the move message in the WM's X event
// queue. The WM honors it on an unmapped, unmanaged root child without touching the tiles.
async fn sync_x11_worker(conn: &RustConnection, root: Window) {
    let Ok(probe) = conn.generate_id() else {
        panic!("cannot allocate X11 barrier window");
    };
    assert!(
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            probe,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .is_ok_and(|c| c.check().is_ok())
    );
    assert!(
        conn.configure_window(probe, &ConfigureWindowAux::new().width(2))
            .is_ok_and(|c| c.check().is_ok())
    );
    assert!(poll_until(Duration::from_secs(2), || read_geom(conn, probe).2 == 2).await);
    assert!(conn.destroy_window(probe).is_ok_and(|c| c.check().is_ok()));
}

// #96: Chrome's single-tab title-bar move specifies neither button nor source indication.
#[allow(clippy::too_many_lines)]
async fn chrome_unspecified_button_swap() {
    use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KeyButMask};

    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock = tmp.path().join("run/s.sock");
    let wal = tmp.path().join("state/recovery.json");
    let cfg = write_ewmh_test_config(tmp.path());
    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;
    let Ok((conn, screen)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };
    let windows = ["Original", "Middle", "Detached"].map(|title| {
        create_test_window(
            &conn,
            root,
            &atoms,
            title,
            atoms._NET_WM_WINDOW_TYPE_NORMAL,
            None,
            None,
        )
    });
    let [_, middle, source] = windows;
    let focused = |win, title| {
        read_input_focus(&conn) == win
            && read_net_active_window(&conn, root, &atoms) == Some(win)
            && ipc_cmd(
                &sock,
                &["list-windows", "--focused", "--format", "%{window-title}"],
            )
            .stdout
            .trim()
                == title
    };
    let frames = || windows.map(|w| read_geom(&conn, w));
    let [left, center, right] = [0, 640, 1280].map(|x| (x, 0, 640, 1080));
    let timeout = Duration::from_secs(4);
    assert!(
        poll_until(timeout, || frames() == [left, center, right]
            && focused(source, "Detached"))
        .await
    );
    let lifetimes =
        || windows.map(|w| read_cardinal_vec(&conn, w, atoms._AEROGRID_WINDOW_LIFETIME));
    let original = lifetimes();
    assert!(
        original
            .iter()
            .all(|m| m.as_ref().is_some_and(|v| v.len() == 4 && v != &[0; 4]))
    );
    assert_ne!(original[0], original[1]);
    assert_ne!(original[0], original[2]);
    assert_ne!(original[1], original[2]);
    let mask = EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
    let attrs = x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(mask);
    assert!(
        conn.change_window_attributes(middle, &attrs)
            .is_ok_and(|c| c.check().is_ok())
    );
    drain_switch_events(&conn);

    let request = async |held| {
        let Some(ptr) = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()) else {
            panic!("query pointer failed");
        };
        assert_eq!((ptr.root_x, ptr.root_y, ptr.child), (1422, 21, source));
        assert_eq!(ptr.mask.contains(KeyButMask::BUTTON1), held);
        send_root_client_message(
            &conn,
            root,
            source,
            atoms._NET_WM_MOVERESIZE,
            [1422, 21, 8, 0, 0],
        );
        sync_x11_worker(&conn, root).await;
    };
    inject_xtest_click(&conn, root, 960, 21);
    assert!(poll_until(timeout, || focused(middle, "Middle")).await);
    inject_xtest_motion(&conn, root, 1422, 21);
    request(false).await;
    assert!(focused(middle, "Middle"));
    assert_eq!(frames(), [left, center, right]);

    let button = |kind| {
        assert!(
            conn.xtest_fake_input(kind, 1, 0, x11rb::NONE, 0, 0, 0)
                .is_ok_and(|c| c.check().is_ok())
        );
    };
    button(BUTTON_PRESS_EVENT);
    assert!(poll_until(timeout, || focused(source, "Detached")).await);
    request(true).await;
    inject_xtest_motion(&conn, root, 242, 21);
    assert!(
        poll_until(timeout, || {
            frames() == [left, center, (100, 0, 640, 1080)] && focused(source, "Detached")
        })
        .await,
        "only the source should track the pointer: {:?}",
        frames()
    );
    button(BUTTON_RELEASE_EVENT);
    assert!(
        poll_until(timeout, || {
            frames() == [right, center, left] && focused(source, "Detached")
        })
        .await,
        "expected ordered swap on release: {:?}",
        frames()
    );
    inject_xtest_click(&conn, root, 960, 21);
    assert!(poll_until(timeout, || focused(middle, "Middle")).await);
    assert_eq!(frames(), [right, center, left]);
    assert_eq!(lifetimes(), original);
    assert!(
        windows
            .iter()
            .all(|&w| read_map_state(&conn, w) == MapState::VIEWABLE)
    );
    assert_controls_untouched(&conn, &atoms, &[(middle, center)]);
    daemon.send_sigterm();
    assert!(poll_until(timeout, || daemon.try_wait().is_some_and(|s| s.success())).await);
}

#[allow(clippy::too_many_lines)]
async fn explicit_button_move_resize() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock = tmp.path().join("run").join("s.sock");
    let wal = tmp.path().join("state").join("recovery.json");
    let cfg = write_ewmh_test_config(tmp.path());

    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;

    let Ok((conn, screen_num)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };

    let win_a = create_test_window(
        &conn,
        root,
        &atoms,
        "WinA",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    let win_b = create_test_window(
        &conn,
        root,
        &atoms,
        "WinB",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        Some([10, 10, 8, 12]),
        None,
    );
    assert!(
        poll_until(Duration::from_secs(4), || {
            read_geom(&conn, win_a) == (0, 0, 960, 1080)
                && read_geom(&conn, win_b) == (950, -8, 980, 1100)
        })
        .await,
        "expected initial split: WinA={:?}, WinB={:?}",
        read_geom(&conn, win_a),
        read_geom(&conn, win_b)
    );

    // 1. Stale/released-button `_NET_WM_MOVERESIZE` on unfocused WinA MUST NOT steal focus from
    //    WinB (`H1`) and MUST NOT leak pointer grab (`C4`, `M4`).
    inject_xtest_click(&conn, root, 1400, 500);
    assert!(
        poll_until(Duration::from_secs(2), || read_input_focus(&conn) == win_b).await,
        "clicking WinB must focus WinB before testing released-button _NET_WM_MOVERESIZE"
    );
    send_root_client_message(
        &conn,
        root,
        win_a,
        atoms._NET_WM_MOVERESIZE,
        [200, 300, 8, 1, 1],
    );
    sync_x11_worker(&conn, root).await;
    assert_eq!(
        read_input_focus(&conn),
        win_b,
        "spoofed/released-button _NET_WM_MOVERESIZE on WinA MUST NOT steal focus from WinB (`H1`, `M4`)"
    );
    inject_xtest_click(&conn, root, 200, 300);
    assert!(
        poll_until(Duration::from_secs(2), || read_input_focus(&conn) == win_a).await,
        "released-button _NET_WM_MOVERESIZE must immediately ungrab pointer so clicks focus WinA (`C4`, `M4`)"
    );

    // 2. Drag-to-resize (`SizeRight` = 3) on WinA by +200px -> WinA widens to 1160px, WinB shrinks to 760px!
    inject_xtest_motion(&conn, root, 950, 500);
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
        1,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.flush();
    send_root_client_message(
        &conn,
        root,
        win_a,
        atoms._NET_WM_MOVERESIZE,
        [950, 500, 3, 1, 1],
    );
    sync_x11_worker(&conn, root).await;
    inject_xtest_motion(&conn, root, 1150, 500);
    assert!(
        poll_until(Duration::from_secs(2), || {
            read_geom(&conn, win_a).2 >= 1100
        })
        .await,
        "active _NET_WM_MOVERESIZE SizeRight must live-resize WinA: {:?}",
        read_geom(&conn, win_a)
    );
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
        1,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            let (ax, _, aw, _) = read_geom(&conn, win_a);
            let (bx, _, bw, _) = read_geom(&conn, win_b);
            // WinB visible width = bw - 20 (`_GTK_FRAME_EXTENTS` left=10, right=10)
            ax == 0
                && (1140..=1180).contains(&aw)
                && i32::from(bx) + 10 == i32::from(aw)
                && (i32::from(aw) + i32::from(bw) - 20) == 1920
        })
        .await,
        "drag-to-resize commit must update tiling weights cleanly: WinA={:?}, WinB={:?}, ptr={:?}, focus=0x{:x}, list={:?}",
        read_geom(&conn, win_a),
        read_geom(&conn, win_b),
        conn.query_pointer(root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|p| (p.root_x, p.root_y, u16::from(p.mask))),
        read_input_focus(&conn),
        ipc_cmd(&sock, &["list-windows", "--all"]).stdout
    );

    // 3. Drag-to-swap (`Move` = 8) WinB (with `_GTK_FRAME_EXTENTS`) onto WinA's left tile -> tiles swap!
    let _ = ipc_cmd(&sock, &["balance-sizes"]);
    assert!(
        poll_until(Duration::from_secs(2), || {
            read_geom(&conn, win_a) == (0, 0, 960, 1080)
                && read_geom(&conn, win_b) == (950, -8, 980, 1100)
        })
        .await
    );
    inject_xtest_motion(&conn, root, 1400, 500);
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
        1,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.flush();
    // Wait for WM's click-to-focus passive GrabButton to focus WinB and replay ButtonPress
    // (matching a real GTK/Qt client, which only sends `_NET_WM_MOVERESIZE` after receiving the
    // replayed ButtonPress!).
    assert!(
        poll_until(Duration::from_secs(2), || read_input_focus(&conn) == win_b).await,
        "pressing Button1 on unfocused WinB must focus WinB and replay pointer"
    );
    send_root_client_message(
        &conn,
        root,
        win_b,
        atoms._NET_WM_MOVERESIZE,
        [1400, 500, 8, 1, 1],
    );
    sync_x11_worker(&conn, root).await;
    inject_xtest_motion(&conn, root, 300, 500);
    assert!(
        poll_until(Duration::from_secs(2), || { read_geom(&conn, win_b).0 < 0 }).await,
        "active _NET_WM_MOVERESIZE Move must move WinB across root: {:?}",
        read_geom(&conn, win_b)
    );
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
        1,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            // Swapped! WinB (left tile visible 0..960 -> outer -10,-8,980,1100), WinA (right 960..1920)
            read_geom(&conn, win_b) == (-10, -8, 980, 1100)
                && read_geom(&conn, win_a) == (960, 0, 960, 1080)
        })
        .await,
        "drag-to-swap commit must swap WinB and WinA preserving _GTK_FRAME_EXTENTS: WinB={:?}, WinA={:?}",
        read_geom(&conn, win_b),
        read_geom(&conn, win_a)
    );

    // 4. `_NET_WM_MOVERESIZE_CANCEL` (11) cancels drag, ungrabs pointer, and restores geometry without swap (`C4`)!
    let keymap = X11Keymap::load_live(&conn);
    let Some(&(alt, _)) = keymap.keycodes_for_keysym(xkeysym::key::Alt_L).first() else {
        panic!("Alt_L missing");
    };
    let input = |event, detail| {
        assert!(
            conn.xtest_fake_input(event, detail, 0, x11rb::NONE, 0, 0, 0)
                .is_ok_and(|request| request.check().is_ok())
        );
    };
    input(x11rb::protocol::xproto::KEY_PRESS_EVENT, alt);
    inject_xtest_motion(&conn, root, 300, 500);
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
        1,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.flush();
    send_root_client_message(
        &conn,
        root,
        win_b,
        atoms._NET_WM_MOVERESIZE,
        [300, 500, 8, 1, 1],
    );
    sync_x11_worker(&conn, root).await;
    inject_xtest_motion(&conn, root, 1400, 500);
    assert!(
        poll_until(Duration::from_secs(2), || {
            read_geom(&conn, win_b).0 > 500
        })
        .await
    );
    send_root_client_message(
        &conn,
        root,
        win_b,
        atoms._NET_WM_MOVERESIZE,
        [0, 0, 11, 0, 1],
    );
    let _ = conn.xtest_fake_input(
        x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
        1,
        0,
        x11rb::NONE,
        0,
        0,
        0,
    );
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_b) == (-10, -8, 980, 1100)
                && read_geom(&conn, win_a) == (960, 0, 960, 1080)
        })
        .await,
        "_NET_WM_MOVERESIZE_CANCEL must restore geometry without swapping: WinB={:?}, WinA={:?}",
        read_geom(&conn, win_b),
        read_geom(&conn, win_a)
    );

    // Alt is still held. Releasing it during the move must not turn the drop into a swap.
    inject_xtest_motion(&conn, root, 300, 20);
    input(x11rb::protocol::xproto::BUTTON_PRESS_EVENT, 1);
    send_root_client_message(
        &conn,
        root,
        win_b,
        atoms._NET_WM_MOVERESIZE,
        [300, 20, 8, 1, 1],
    );
    sync_x11_worker(&conn, root).await;
    inject_xtest_motion(&conn, root, 1100, 20);
    assert!(poll_until(Duration::from_secs(2), || read_geom(&conn, win_b).0 == 790).await);
    input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, alt);
    input(x11rb::protocol::xproto::BUTTON_RELEASE_EVENT, 1);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_geom(&conn, win_b) == (790, -8, 980, 1100)
                && read_geom(&conn, win_a) == (0, 0, 1920, 1080)
        })
        .await,
        "Alt drop should preserve GTK frame and reflow the other tile: {:?} {:?}",
        read_geom(&conn, win_b),
        read_geom(&conn, win_a)
    );

    daemon.send_sigterm();
    assert!(poll_until(Duration::from_secs(3), || daemon.try_wait().is_some()).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l5_x11_same_socket_replace_preserves_ewmh_and_recovers_hidden() {
    same_socket_replace(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_crash_during_same_socket_replace() {
    same_socket_replace(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x11_pidless_crash_during_same_socket_replace() {
    same_socket_replace(true, true).await;
}

#[allow(clippy::too_many_lines)]
async fn same_socket_replace(crash: bool, pidless: bool) {
    use aero_backend_linux_x11::atoms::intern_wm_selection_atom;
    use std::os::unix::process::ExitStatusExt;
    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    // Exact SAME socket and WAL path for Instance A and Instance B (`C5`)!
    let sock = tmp.path().join("run").join("s.sock");
    let wal = tmp.path().join("state").join("recovery.json");
    let cfg = write_ewmh_test_config(tmp.path());

    let mut daemon_a = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &[]);
    wait_for_socket(&sock).await;

    let Ok((conn, screen_num)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };

    if pidless {
        assert!(conn.grab_server().is_ok_and(|c| c.check().is_ok()));
    }
    let win = create_test_window(
        &conn,
        root,
        &atoms,
        "SameSocketTarget",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    if pidless {
        assert!(
            conn.delete_property(win, atoms._NET_WM_PID)
                .is_ok_and(|c| c.check().is_ok())
        );
        assert!(conn.ungrab_server().is_ok_and(|c| c.check().is_ok()));
    }
    assert!(
        poll_until(Duration::from_secs(3), || {
            ipc_cmd(&sock, &["list-windows", "--all"])
                .stdout
                .contains("SameSocketTarget")
        })
        .await
    );
    // Hide window on ws1 by switching to ws2.
    let expected_pid = if pidless { 0 } else { std::process::id() };
    assert_eq!(ipc_cmd(&sock, &["workspace", "2"]).exit_code, 0);
    assert!(
        poll_until(Duration::from_secs(3), || {
            observed_visibility(&conn, &atoms, win) == Some(false)
                && journal_matches_client(&wal, daemon_a.pid(), &[win], expected_pid)
        })
        .await
    );

    let marker = read_cardinal_vec(&conn, win, atoms._AEROGRID_WINDOW_LIFETIME);
    assert_eq!(marker.as_ref().map(Vec::len), Some(4));
    if pidless {
        let doc = aero_daemon::wal::read_and_verify_wal(&wal)
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("missing WAL"));
        assert_eq!(doc.payload.entries[0].pid, 0);
        assert_eq!(doc.payload.entries[0].process_start_time, 0);
        let aero_platform::HideMethod::X11UnmapMarked(token) = doc.payload.entries[0].hide_method
        else {
            panic!("unmarked journal")
        };
        assert_eq!(marker.as_deref(), Some(token.as_slice()));
    }
    let selection = intern_wm_selection_atom(&conn, screen_num).unwrap_or_else(|e| panic!("{e}"));
    let owner = || {
        conn.get_selection_owner(selection)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.owner)
            .filter(|&w| w != x11rb::NONE)
    };
    let old = owner().unwrap_or_else(|| panic!("missing original WM"));
    // A client outside the tiling tree must survive both owners untouched.
    let control = conn.generate_id().unwrap_or_else(|e| panic!("{e}"));
    let attrs = CreateWindowAux::new()
        .override_redirect(1)
        .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE);
    assert!(
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            control,
            root,
            27,
            49,
            115,
            93,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &attrs
        )
        .is_ok_and(|c| c.check().is_ok())
    );
    assert!(conn.map_window(control).is_ok_and(|c| c.check().is_ok()));
    assert_eq!(read_map_state(&conn, control), MapState::VIEWABLE);
    drain_switch_events(&conn);
    if crash {
        // Hold A before it can handle SelectionClear. ChildGuard kills and
        // reaps this private daemon even if the replacement fails to start.
        use rustix::process::{Pid, Signal, kill_process};
        assert!(kill_process(Pid::from_child(&daemon_a.child), Signal::STOP).is_ok());
        let status = format!("/proc/{}/status", daemon_a.pid());
        assert!(
            poll_until(Duration::from_secs(2), || std::fs::read_to_string(&status)
                .is_ok_and(|s| s.lines().any(|l| l.starts_with("State:\tT"))))
            .await
        );
        assert_eq!(owner(), Some(old));
        assert_eq!(observed_visibility(&conn, &atoms, win), Some(false));
        assert!(journal_matches_client(
            &wal,
            daemon_a.pid(),
            &[win],
            expected_pid
        ));
    }
    // Spawn Instance B with `--replace` pointing at the EXACT SAME `--socket` and `--wal-path` (`C5`)!
    let mut daemon_b = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--replace"]);
    let replacement = if crash {
        assert!(poll_until(Duration::from_secs(3), || owner().is_some_and(|w| w != old)).await);
        let new_owner = owner()
            .filter(|&w| w != old)
            .unwrap_or_else(|| panic!("lost replacement"));
        assert_eq!(observed_visibility(&conn, &atoms, win), Some(false));
        assert!(journal_matches_client(
            &wal,
            daemon_a.pid(),
            &[win],
            expected_pid
        ));
        assert!(daemon_a.child.kill().is_ok());
        assert_eq!(daemon_a.child.wait().ok().and_then(|s| s.signal()), Some(9));
        Some(new_owner)
    } else {
        assert!(
            poll_until(Duration::from_secs(5), || {
                daemon_a.try_wait().is_some_and(|st| st.success())
            })
            .await,
            "Instance A must exit 0 cleanly on SelectionClear during same-socket --replace (`C5`)"
        );
        None
    };
    wait_for_socket(&sock).await;

    assert!(
        poll_until(Duration::from_secs(3), || {
            observed_visibility(&conn, &atoms, win) == Some(true)
                && read_geom(&conn, win) == (0, 0, 1920, 1080)
                && matches!(wal.try_exists(), Ok(false))
                && {
                    let answer = ipc_cmd(&sock, &["list-windows", "--all"]);
                    answer.exit_code == 0 && answer.stdout.contains("SameSocketTarget")
                }
        })
        .await,
        "Instance B must bind same socket, adopt restored window, and serve IPC (`C5`)"
    );
    // Verify Instance A did NOT delete Instance B's root EWMH properties on SelectionClear (`H3`)!
    assert_eq!(
        read_cardinal_vec(&conn, win, atoms._AEROGRID_WINDOW_LIFETIME),
        marker
    );
    let check_win = conn
        .get_property(
            false,
            root,
            atoms._NET_SUPPORTING_WM_CHECK,
            AtomEnum::WINDOW,
            0,
            1,
        )
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32()?.next());
    assert!(
        check_win.is_some_and(|w| w != old
            && Some(w) == owner()
            && replacement.is_none_or(|id| id == w)),
        "Instance B's _NET_SUPPORTING_WM_CHECK must remain intact after Instance A SelectionClear (`H3`)"
    );
    assert!(
        read_atom_vec(&conn, root, atoms._NET_SUPPORTED).is_some(),
        "Instance B's _NET_SUPPORTED must remain intact after Instance A SelectionClear (`H3`)"
    );

    daemon_b.send_sigterm();
    assert!(
        poll_until(Duration::from_secs(3), || {
            daemon_b.try_wait().is_some_and(|st| st.success())
        })
        .await,
        "Instance B must exit 0 cleanly after SIGTERM"
    );
    assert_eq!(observed_visibility(&conn, &atoms, win), Some(true));
    assert_eq!(read_geom(&conn, win), (0, 0, 1920, 1080));
    assert!(matches!(wal.try_exists(), Ok(false)));
    assert_eq!(read_map_state(&conn, control), MapState::VIEWABLE);
    assert_eq!(read_geom(&conn, control), (27, 49, 115, 93));
    assert_controls_untouched(&conn, &atoms, &[(control, (27, 49, 115, 93))]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l5_x11_live_use_physical_preset_reload() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock = tmp.path().join("run").join("s.sock");
    let wal = tmp.path().join("state").join("recovery.json");
    let cfg = tmp.path().join("aerogrid-preset.toml");
    let initial_toml = r"
config-version = 2
[key-mapping]
preset = 'dvorak'
[os.linux.key-mapping]
use-physical-preset = false
[mode.main.binding]
alt-s = 'workspace 2'
";
    assert!(std::fs::write(&cfg, initial_toml).is_ok());

    let mut daemon = spawn_aerogrid_daemon(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
    wait_for_socket(&sock).await;

    let Ok((conn, screen_num)) = RustConnection::connect(Some(&xvfb.display)) else {
        panic!("connect failed");
    };
    let root = conn.setup().roots[screen_num].root;
    let Ok(atoms) = intern_all_atoms(&conn) else {
        panic!("atoms failed");
    };
    let _win = create_test_window(
        &conn,
        root,
        &atoms,
        "PresetBarrier",
        atoms._NET_WM_WINDOW_TYPE_NORMAL,
        None,
        None,
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            ipc_cmd(&sock, &["list-windows", "--all"])
                .stdout
                .contains("PresetBarrier")
        })
        .await
    );
    let live_keymap = X11Keymap::load_live(&conn);

    // With `use-physical-preset = false` (default Linux XKB), logical `alt-s` fires on XKB keysym `s`!
    inject_xtest_chord(&conn, &live_keymap, true, xkeysym::key::s);
    assert!(
        poll_until(Duration::from_secs(2), || {
            ipc_cmd(&sock, &["list-workspaces", "--focused"])
                .stdout
                .trim()
                == "2"
        })
        .await,
        "logical alt-s must switch to workspace 2 when use-physical-preset = false"
    );

    // Reset to workspace 1, flip `use-physical-preset = true` in TOML, and `reload-config` live (`H4`)!
    // Under Dvorak preset, logical `s` maps to ANSI physical `;` (`semicolon`), so XKB keysym `;`
    // MUST now trigger `workspace 2` on the QWERTY Xvfb keymap!
    assert_eq!(ipc_cmd(&sock, &["workspace", "1"]).exit_code, 0);
    let updated_toml =
        initial_toml.replace("use-physical-preset = false", "use-physical-preset = true");
    assert!(std::fs::write(&cfg, updated_toml).is_ok());
    let reload = ipc_cmd(&sock, &["reload-config"]);
    assert_eq!(reload.exit_code, 0, "reload stderr: {}", reload.stderr);
    // Happens-before barrier (`M4`): wait for `X11Worker` to apply `UpdateRuntimeConfig` +
    // `SetActiveBindings` before injecting `alt+;`!
    let _ = conn.get_input_focus().ok().and_then(|c| c.reply().ok());
    assert_eq!(ipc_cmd(&sock, &["debug-windows"]).exit_code, 0);

    inject_xtest_chord(&conn, &live_keymap, true, xkeysym::key::semicolon);
    assert!(
        poll_until(Duration::from_secs(2), || {
            ipc_cmd(&sock, &["list-workspaces", "--focused"])
                .stdout
                .trim()
                == "2"
        })
        .await,
        "after live reload-config with use-physical-preset = true (dvorak), physical semicolon must trigger alt-s (`H4`)"
    );

    daemon.send_sigterm();
    assert!(poll_until(Duration::from_secs(3), || daemon.try_wait().is_some()).await);
}
