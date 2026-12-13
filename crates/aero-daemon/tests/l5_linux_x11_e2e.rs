#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

//! L5 Real-OS Linux X11 E2E Harness (`Xvfb + RANDR + XTEST`) & Dynamic-Link Audit
//! (`TDD.md §8.1–§8.2, §10.2, §12.1 L5`, `AGENTS.md §2.2–§2.4`).
//!
//! Spawns real `Xvfb`, real `xrandr --setmonitor` dual virtual monitors, real `aerospaced`
//! processes (with Layer-2 `--watchdog`), real `x11rb` client windows, and real `XTEST`
//! keystrokes — zero mocks, zero `std::thread::sleep`.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use aero_backend_linux_x11::atoms::{X11Atoms, intern_all_atoms};
use aero_backend_linux_x11::icccm::WM_STATE_ICONIC;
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

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn send_sigterm(&self) {
        let status = Command::new("python3")
            .args([
                "-c",
                "import os, signal, sys; os.kill(int(sys.argv[1]), signal.SIGTERM)",
                &self.pid().to_string(),
            ])
            .status();
        assert!(
            status.as_ref().is_ok_and(std::process::ExitStatus::success),
            "failed to send SIGTERM to pid {}: {status:?}",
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
        "aerospaced IPC socket '{}' never became ready",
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

fn spawn_aerospaced(
    display: &str,
    sock: &Path,
    wal: &Path,
    cfg: &Path,
    extra_args: &[&str],
) -> ChildGuard {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aerospaced"));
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
    .args(extra_args)
    .stdout(Stdio::null())
    .stderr(Stdio::inherit());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => panic!("failed to spawn aerospaced: {err}"),
    };
    ChildGuard { child }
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
    if with_alt {
        if let Some(alt) = alt_kc {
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
    let cfg = dir.join("aerospace.toml");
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

    let mut daemon = spawn_aerospaced(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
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
            if !ev.server_generated() {
                if let Event::ConfigureNotify(cn) = ev {
                    if cn.window == win_a
                        && cn.x == 0
                        && cn.y == 32
                        && cn.width == 960
                        && cn.height == 1048
                    {
                        got_synthetic_configure = true;
                    }
                }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l5_x11_sigkill_watchdog_crash_recovery_and_icccm_replace_yield() {
    let xvfb = XvfbSession::start(1920, 1080).await;
    let Ok(tmp) = tempfile::tempdir() else {
        panic!("tempdir failed");
    };
    let sock1 = tmp.path().join("run1").join("s.sock");
    let wal1 = tmp.path().join("state1").join("recovery.json");
    let cfg = write_test_config(tmp.path());

    // 1. Spawn real aerospaced WITH Layer-2 `--watchdog` enabled!
    let mut daemon1 = spawn_aerospaced(&xvfb.display, &sock1, &wal1, &cfg, &[]);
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

    // SIGKILL (`kill -9`) aerospaced! Layer-2 `--watchdog` MUST detect EOF + acquire s.lock +
    // verify BLAKE3 WAL + remap CrashTarget back to VIEWABLE + remove consumed WAL!
    daemon1.kill_sigkill();
    assert!(
        poll_until(Duration::from_secs(4), || {
            read_map_state(&conn, win) == MapState::VIEWABLE
                && !has_hidden_atom(&conn, &atoms, win)
                && !wal1.exists()
        })
        .await,
        "Layer-2 --watchdog MUST recover hidden window after SIGKILL and prune WAL!"
    );

    // 2. ICCCM `--replace`: Instance A holds WM_S0 & hides `win`; Instance B runs `--replace` ->
    //    Instance A yields on SelectionClear (remapping `win`) and Instance B takes over WM_S0!
    let sock_a = tmp.path().join("run_a").join("s.sock");
    let wal_a = tmp.path().join("state_a").join("recovery.json");
    let mut daemon_a = spawn_aerospaced(&xvfb.display, &sock_a, &wal_a, &cfg, &["--no-watchdog"]);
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
    let mut daemon_b = spawn_aerospaced(
        &xvfb.display,
        &sock_b,
        &wal_b,
        &cfg,
        &["--replace", "--no-watchdog"],
    );
    wait_for_socket(&sock_b).await;

    // Instance A exited cleanly on SelectionClear AND Instance B adopted `win`!
    assert!(
        poll_until(Duration::from_secs(3), || daemon_a.try_wait().is_some()).await,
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

fn write_ffm_test_config(dir: &Path) -> PathBuf {
    let cfg = dir.join("aerospace-ffm.toml");
    let toml = r"
config-version = 2
[focus-follows-mouse]
enabled = true

[mode.main.binding]
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'
";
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
    let cfg = write_ffm_test_config(tmp.path());

    let mut daemon = spawn_aerospaced(&xvfb.display, &sock, &wal, &cfg, &["--no-watchdog"]);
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
    assert!(
        poll_until(Duration::from_secs(4), || {
            read_geom(&conn, win_a) == (0, 0, 960, 1080)
                && read_geom(&conn, win_b) == (960, 0, 960, 1080)
        })
        .await,
        "expected initial 50/50 tile split: WinA={:?}, WinB={:?}",
        read_geom(&conn, win_a),
        read_geom(&conn, win_b)
    );

    // 1. Click-to-focus (`C3`): clicking unfocused WinA & WinB MUST move X11 input focus AND
    //    `_NET_ACTIVE_WINDOW` AND Brain focus!
    inject_xtest_click(&conn, root, 200, 300);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_input_focus(&conn) == win_a
                && read_net_active_window(&conn, root, &atoms) == Some(win_a)
                && ipc_cmd(&sock, &["list-windows", "--focused"])
                    .stdout
                    .contains("WinA")
        })
        .await,
        "clicking WinA must transfer X11 input focus (got focus=0x{:x}, active={:?})",
        read_input_focus(&conn),
        read_net_active_window(&conn, root, &atoms)
    );
    inject_xtest_click(&conn, root, 1200, 300);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_input_focus(&conn) == win_b
                && read_net_active_window(&conn, root, &atoms) == Some(win_b)
                && ipc_cmd(&sock, &["list-windows", "--focused"])
                    .stdout
                    .contains("WinB")
        })
        .await,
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
    tokio::time::sleep(Duration::from_millis(80)).await;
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
    assert!(poll_until(Duration::from_secs(2), || read_input_focus(&conn) == win_a).await);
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
    tokio::time::sleep(Duration::from_millis(120)).await;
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
    let _ = conn.configure_window(
        win_a,
        &ConfigureWindowAux::new()
            .x(100)
            .y(100)
            .width(300)
            .height(300),
    );
    let _ = conn.flush();
    tokio::time::sleep(Duration::from_millis(80)).await;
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
    //    mouse movement into WinB (left tile, x=0..960) fire FFM cleanly!
    assert_eq!(
        ipc_cmd(&sock, &["move-mouse", "window-force-center"]).exit_code,
        0
    );
    tokio::time::sleep(Duration::from_millis(160)).await;
    inject_xtest_motion(&conn, root, 300, 500);
    assert!(
        poll_until(Duration::from_secs(3), || {
            read_input_focus(&conn) == win_b
                && ipc_cmd(&sock, &["list-windows", "--focused"])
                    .stdout
                    .contains("WinB")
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
                && wal.exists()
        })
        .await
    );
    // Unsolicited `map_window` on hidden WinB must NOT leak it onscreen; instead sets DEMANDS_ATTENTION!
    let _ = conn.map_window(win_b);
    let _ = conn.flush();
    assert!(
        poll_until(Duration::from_secs(2), || {
            has_state_atom(&conn, &atoms, win_b, atoms._NET_WM_STATE_DEMANDS_ATTENTION)
        })
        .await,
        "hidden MapRequest must flag _NET_WM_STATE_DEMANDS_ATTENTION"
    );
    assert_eq!(
        read_map_state(&conn, win_b),
        MapState::UNMAPPED,
        "hidden MapRequest must NOT map WinB onto active workspace"
    );

    // Spawning a duplicate aerospaced pointing at the live socket + WAL MUST fail exit 2
    // WITHOUT disturbing Daemon #1's hidden windows!
    let dup_out = Command::new(env!("CARGO_BIN_EXE_aerospaced"))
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
    tokio::time::sleep(Duration::from_millis(80)).await;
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
    let bin = env!("CARGO_BIN_EXE_aerospaced");
    let output = match Command::new("readelf").args(["-d", bin]).output() {
        Ok(o) => o,
        Err(err) => panic!("failed to invoke readelf -d on '{bin}': {err}"),
    };
    assert!(output.status.success(), "readelf failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for forbidden in ["libxcb", "libxkbcommon"] {
        assert!(
            !stdout.contains(forbidden),
            "aerospaced binary MUST NOT dynamically link '{forbidden}' (TDD.md §8.1, AGENTS.md §4):\n{stdout}"
        );
    }
}
