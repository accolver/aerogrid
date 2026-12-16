//! Persistent Xvfb fixture for `loaded.py`. Each process owns a distinct `WM_CLASS`.
#![forbid(unsafe_code)]

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{self, Write};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt, CreateWindowAux, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MapState,
        PropMode, Window, WindowClass,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::wrapper::ConnectionExt as _;

    let display = std::env::var("AEROGRID_TEST_DISPLAY")?;
    let (conn, screen) = x11rb::connect(Some(&display))?;
    let root = conn.setup().roots[screen].root;
    let pid = std::process::id();
    let pid_atom = conn.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
    let count: usize = std::env::args().nth(1).ok_or("missing count")?.parse()?;
    let mut windows = Vec::new();
    for _ in 0..count {
        let id = conn.generate_id()?;
        conn.create_window(
            0,
            id,
            root,
            50,
            50,
            400,
            300,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        conn.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            format!("load{pid}\0Load{pid}\0").as_bytes(),
        )?
        .check()?;
        conn.change_property32(PropMode::REPLACE, id, pid_atom, AtomEnum::CARDINAL, &[pid])?
            .check()?;
        conn.map_window(id)?.check()?;
        windows.push(id);
    }
    println!("{}", serde_json::to_string(&windows)?);
    io::stdout().flush()?;
    for line in io::stdin().lines() {
        let line = line?;
        match line.as_str() {
            "1" | "2" => {
                // Xvfb's default evdev keymap: Alt_L, 1, 2.
                let key = if line == "1" { 10 } else { 11 };
                for (event, code) in [
                    (KEY_PRESS_EVENT, 64),
                    (KEY_PRESS_EVENT, key),
                    (KEY_RELEASE_EVENT, key),
                    (KEY_RELEASE_EVENT, 64),
                ] {
                    conn.xtest_fake_input(event, code, 0, 0, 0, 0, 0)?.check()?;
                }
                println!("null");
            }
            "wal" => {
                let path = std::path::Path::new("state/recovery.json");
                let doc = aero_daemon::wal::read_and_verify_wal(path)?;
                let state = doc.map(|doc| {
                    let entries: Vec<_> = doc
                        .payload
                        .entries
                        .iter()
                        .map(|e| (e.handle.0, e.pid))
                        .collect();
                    (doc.payload.daemon_pid, entries)
                });
                println!("{}", serde_json::to_string(&state)?);
            }
            _ => {
                let ids: Vec<Window> = serde_json::from_str(&line)?;
                // Pipeline the whole observation instead of paying 51 round trips.
                let pending = ids
                    .iter()
                    .map(|&id| conn.get_window_attributes(id))
                    .collect::<Result<Vec<_>, _>>()?;
                let focus = conn.get_input_focus()?;
                let mut visible = Vec::new();
                for (id, cookie) in ids.iter().zip(pending) {
                    match cookie.reply()?.map_state {
                        MapState::VIEWABLE => visible.push(id),
                        MapState::UNMAPPED => {}
                        _ => return Err("unexpected unviewable child".into()),
                    }
                }
                println!(
                    "{}",
                    serde_json::to_string(&(focus.reply()?.focus, visible))?
                );
            }
        }
        io::stdout().flush()?;
    }
    Ok(())
}
