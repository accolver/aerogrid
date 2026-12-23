//! ICCCM §2.8 Manager Selection (`WM_S0`), EWMH property read/write, ICCCM §4.1.5 synthetic
//! `ConfigureNotify`, ICCCM §4.1.7 4-model focus transfer, and standalone WAL crash recovery
//! (`TDD.md §8.2, §10.2`).

use std::time::{Duration, Instant};

use aero_classify::WindowDecision;
use aero_classify::x11::{
    X11FocusModel, X11GtkFrameExtents, X11SizeHints, X11StrutPartial, X11WindowClassification,
    X11WindowSnapshot, X11WindowType, X11WmState, classify_x11_window_full,
};
use aero_platform::{HideMethod, PlatformWindowHandle, RecoveryEntry, Rect, RestoreSummary};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureNotifyEvent,
    ConnectionExt as XprotoExt, CreateWindowAux, EventMask, InputFocus, MapState, PropMode, Screen,
    Timestamp, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

use crate::atoms::{X11Atoms, intern_all_atoms};
use crate::backend::X11Error;

/// Saturating clamp from `i32` into X11 `i16` coordinate range (`L3`).
#[must_use]
pub(crate) fn clamp_i16(v: i32) -> i16 {
    let clamped = v.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
    i16::try_from(clamped).unwrap_or(0)
}

/// Saturating clamp from `i32` into non-zero X11 `u16` dimension range `1..=u16::MAX` (`L3`).
#[must_use]
pub(crate) fn clamp_u16_dim(v: i32) -> u16 {
    let clamped = v.clamp(1, i32::from(u16::MAX));
    u16::try_from(clamped).unwrap_or(1)
}

/// Reads Linux `/proc/<pid>/stat` field 22 (`starttime` in clock ticks since boot) in pure safe
/// Rust (`C2`, `TDD.md §10.1–§10.2`) to prevent recycled PIDs from matching stale WAL entries.
#[must_use]
pub fn read_proc_start_time(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_proc_stat_start_time(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_start_time(raw: &str) -> Option<u64> {
    // Field 2 `(comm)` can contain spaces and `)` so ALWAYS split after the LAST `')'`.
    let rparen = raw.rfind(')')?;
    let after = raw.get(rparen + 1..)?.trim_start();
    // Fields after `(comm)` start at field 3 (index 0) -> field 22 (`starttime`) is index 19.
    after.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// ICCCM `WM_STATE` constants (`WithdrawnState = 0`, `NormalState = 1`, `IconicState = 3`).
pub const WM_STATE_WITHDRAWN: u32 = 0;
pub const WM_STATE_NORMAL: u32 = 1;
pub const WM_STATE_ICONIC: u32 = 3;

const REPLACE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const PROP_MAX_LEN: u32 = 4096;

/// Active ICCCM §2.8 window manager ownership state.
#[derive(Debug, Clone, Copy)]
pub struct WmOwnership {
    pub wm_check_win: Window,
    pub wm_selection_atom: Atom,
    pub last_timestamp: Timestamp,
}

/// Complete inspected X11 window snapshot + classification metadata.
#[derive(Debug, Clone)]
pub struct InspectedX11Window {
    pub window: Window,
    pub pid: u32,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub outer_rect: Rect,
    pub visible_rect: Rect,
    pub map_state: MapState,
    pub wm_state_code: Option<u32>,
    pub snapshot: X11WindowSnapshot,
    pub classification: X11WindowClassification,
    pub strut: Option<X11StrutPartial>,
}

/// Acquires ICCCM §2.8 Manager Selection (`WM_S{screen}`), creates & maps the offscreen 1×1
/// `INPUT_ONLY` `wm_check_win`, enforces `--replace` / GNOME-KDE refusal, broadcasts `MANAGER`,
/// selects `SubstructureRedirectMask | SubstructureNotifyMask` on `root`, and publishes EWMH root
/// properties (`TDD.md §8.1–§8.2`).
pub fn acquire_wm_ownership(
    conn: &RustConnection,
    screen: &Screen,
    atoms: &X11Atoms,
    wm_selection_atom: Atom,
    replace: bool,
    force_replace_de: bool,
) -> Result<WmOwnership, X11Error> {
    let root = screen.root;
    let wm_check_win = create_mapped_wm_check_window(conn, root, atoms)?;
    let ts = fetch_server_timestamp(conn, wm_check_win, atoms)?;

    let old_owner = conn.get_selection_owner(wm_selection_atom)?.reply()?.owner;
    if old_owner != x11rb::NONE && old_owner != wm_check_win {
        let old_wm_name = read_running_wm_name(conn, root, old_owner, atoms);
        if !replace {
            let label = if old_wm_name.is_empty() {
                format!("0x{old_owner:x}")
            } else {
                old_wm_name
            };
            return Err(X11Error::WmAlreadyRunning(label));
        }
        if !force_replace_de && is_protected_desktop_wm(&old_wm_name) {
            return Err(X11Error::RefusedDesktopWmReplace(old_wm_name));
        }
        let _ = conn.change_window_attributes(
            old_owner,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY),
        );
        conn.set_selection_owner(wm_check_win, wm_selection_atom, ts)?;
        conn.flush()?;
        if conn.get_selection_owner(wm_selection_atom)?.reply()?.owner != wm_check_win {
            return Err(X11Error::SelectionAcquireFailed);
        }
        wait_for_old_wm_exit(conn, old_owner, wm_selection_atom)?;
    } else {
        conn.set_selection_owner(wm_check_win, wm_selection_atom, ts)?;
        conn.flush()?;
        if conn.get_selection_owner(wm_selection_atom)?.reply()?.owner != wm_check_win {
            return Err(X11Error::SelectionAcquireFailed);
        }
    }

    // Broadcast ICCCM §2.8 MANAGER ClientMessage on root.
    let manager_msg = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: root,
        type_: atoms.MANAGER,
        data: ClientMessageData::from([ts, wm_selection_atom, wm_check_win, 0, 0]),
    };
    conn.send_event(false, root, EventMask::STRUCTURE_NOTIFY, manager_msg)?;

    // Claim SubstructureRedirect on root (catches non-ICCCM WMs like `dwm` via BadAccess!).
    let root_mask = EventMask::SUBSTRUCTURE_REDIRECT
        | EventMask::SUBSTRUCTURE_NOTIFY
        | EventMask::PROPERTY_CHANGE
        | EventMask::ENTER_WINDOW
        | EventMask::FOCUS_CHANGE;
    conn.change_window_attributes(
        root,
        &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(root_mask),
    )?
    .check()
    .map_err(|err| X11Error::SubstructureRedirectDenied(err.to_string()))?;

    // Publish EWMH `_NET_SUPPORTING_WM_CHECK` and `_NET_SUPPORTED`.
    conn.change_property32(
        PropMode::REPLACE,
        root,
        atoms._NET_SUPPORTING_WM_CHECK,
        AtomEnum::WINDOW,
        &[wm_check_win],
    )?;
    let supported = atoms.supported_ewmh_atoms(false);
    conn.change_property32(
        PropMode::REPLACE,
        root,
        atoms._NET_SUPPORTED,
        AtomEnum::ATOM,
        &supported,
    )?;
    conn.flush()?;

    Ok(WmOwnership {
        wm_check_win,
        wm_selection_atom,
        last_timestamp: ts,
    })
}

fn create_mapped_wm_check_window(
    conn: &RustConnection,
    root: Window,
    atoms: &X11Atoms,
) -> Result<Window, X11Error> {
    let win = conn.generate_id()?;
    let aux = CreateWindowAux::new()
        .override_redirect(1)
        .event_mask(EventMask::PROPERTY_CHANGE);
    conn.create_window(
        0,
        win,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        x11rb::COPY_FROM_PARENT,
        &aux,
    )?
    .check()?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_SUPPORTING_WM_CHECK,
        AtomEnum::WINDOW,
        &[win],
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_NAME,
        atoms.UTF8_STRING,
        b"AeroGridDaemon",
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        atoms.WM_CLASS,
        AtomEnum::STRING,
        b"aerogrid-daemon\0AeroGridDaemon\0",
    )?;
    // Map `wm_check_win` so `SetInputFocus(..., wm_check_win, ts)` NEVER fails with `BadMatch`!
    conn.map_window(win)?.check()?;
    conn.flush()?;
    Ok(win)
}

/// Waits for the next X11 `(Event, u64)` without hanging past `deadline` (`H1`).
///
/// Uses safe `rustix::event::poll` on the underlying `DefaultStream` FD on Unix so zero incoming
/// X11 traffic still enforces exact deadlines (zero `std::thread::sleep`, zero `unsafe`).
pub fn poll_event_with_seq_before_deadline(
    conn: &RustConnection,
    deadline: Instant,
) -> Result<Option<(Event, u64)>, X11Error> {
    #[cfg(not(unix))]
    {
        if let Some(pair) = conn.poll_for_event_with_sequence()? {
            return Ok(Some(pair));
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(None);
        };
        if remaining.is_zero() {
            return Ok(None);
        }
        Ok(Some(conn.wait_for_event_with_sequence()?))
    }

    #[cfg(unix)]
    {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        loop {
            if let Some(pair) = conn.poll_for_event_with_sequence()? {
                return Ok(Some(pair));
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            if remaining.is_zero() {
                return Ok(None);
            }

            let ts = Timespec::try_from(remaining).unwrap_or(Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            });
            let mut fds = [PollFd::new(conn.stream(), PollFlags::IN)];
            match poll(&mut fds, Some(&ts)) {
                Ok(0) => return Ok(None),
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(err) => {
                    return Err(X11Error::Connection(
                        x11rb::errors::ConnectionError::IoError(std::io::Error::from(err)),
                    ));
                }
            }
        }
    }
}

/// Fetches a genuine monotonically advancing X server timestamp via a zero-length `PropertyNotify`
/// on `wm_check_win` (`TDD.md §8.2`), strictly bounded by a 2-second poll deadline (`H1`).
pub fn fetch_server_timestamp(
    conn: &RustConnection,
    wm_check_win: Window,
    atoms: &X11Atoms,
) -> Result<Timestamp, X11Error> {
    conn.change_property8(
        PropMode::APPEND,
        wm_check_win,
        atoms._AERO_TIMESTAMP,
        AtomEnum::STRING,
        &[],
    )?;
    conn.flush()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while let Some((ev, _seq)) = poll_event_with_seq_before_deadline(conn, deadline)? {
        if let Event::PropertyNotify(pn) = ev {
            if pn.window == wm_check_win && pn.atom == atoms._AERO_TIMESTAMP {
                return Ok(pn.time);
            }
        }
    }
    Err(X11Error::TimestampTimeout)
}

/// Resolves the running WM's name from BOTH the `WM_S{n}` selection owner window AND the root
/// `_NET_SUPPORTING_WM_CHECK` window (verifying its back-pointer), catching GNOME-on-X11 / Mutter
/// where the two windows differ (`H1`, `TDD.md §8.1`).
fn read_running_wm_name<C: Connection>(
    conn: &C,
    root: Window,
    old_owner: Window,
    atoms: &X11Atoms,
) -> String {
    let owner_name = read_window_name(conn, old_owner, atoms).unwrap_or_default();
    if is_protected_desktop_wm(&owner_name) {
        return owner_name;
    }
    if let Some(check_win) = read_u32_prop(
        conn,
        root,
        atoms._NET_SUPPORTING_WM_CHECK,
        AtomEnum::WINDOW.into(),
    ) {
        if check_win != x11rb::NONE {
            let verified = read_u32_prop(
                conn,
                check_win,
                atoms._NET_SUPPORTING_WM_CHECK,
                AtomEnum::WINDOW.into(),
            ) == Some(check_win);
            if verified {
                if let Some(check_name) = read_window_name(conn, check_win, atoms) {
                    if is_protected_desktop_wm(&check_name) || owner_name.is_empty() {
                        return check_name;
                    }
                }
            }
        }
    }
    owner_name
}

fn is_protected_desktop_wm(wm_name: &str) -> bool {
    let lower = wm_name.to_ascii_lowercase();
    lower.contains("gnome shell") || lower.contains("mutter") || lower.contains("kwin")
}

fn wait_for_old_wm_exit(
    conn: &RustConnection,
    old_owner: Window,
    wm_selection_atom: Atom,
) -> Result<(), X11Error> {
    let deadline = Instant::now() + REPLACE_WAIT_TIMEOUT;
    loop {
        if conn.get_window_attributes(old_owner)?.reply().is_err() {
            return Ok(());
        }
        let Some((ev, _seq)) = poll_event_with_seq_before_deadline(conn, deadline)? else {
            return Err(X11Error::OldWmReplaceTimeout(old_owner));
        };
        match ev {
            Event::DestroyNotify(dn) if dn.window == old_owner => return Ok(()),
            Event::SelectionClear(sc) if sc.selection == wm_selection_atom => {
                return Err(X11Error::SelectionAcquireFailed);
            }
            _ => {}
        }
    }
}

/// Inspects an X11 window's ICCCM/EWMH properties and runs `aero_classify::x11`.
pub fn inspect_window<C: Connection>(
    conn: &C,
    screen: &Screen,
    atoms: &X11Atoms,
    win: Window,
) -> Result<InspectedX11Window, X11Error> {
    let attrs = conn.get_window_attributes(win)?.reply()?;
    let geom = conn.get_geometry(win)?.reply()?;
    let outer_rect = Rect::new(
        i32::from(geom.x),
        i32::from(geom.y),
        i32::from(geom.width),
        i32::from(geom.height),
    );

    let (wm_class_instance, wm_class_name) = read_wm_class(conn, win, atoms);
    let title = read_window_name(conn, win, atoms).unwrap_or_default();
    let pid = read_u32_prop(conn, win, atoms._NET_WM_PID, AtomEnum::CARDINAL.into()).unwrap_or(0);
    let transient_for = read_u32_prop(conn, win, atoms.WM_TRANSIENT_FOR, AtomEnum::WINDOW.into());
    let wm_state_code = read_u32_prop(conn, win, atoms.WM_STATE, atoms.WM_STATE);
    let window_types = read_window_types(conn, win, atoms);
    let wm_state = read_net_wm_state(conn, win, atoms);
    let size_hints = read_wm_normal_hints(conn, win, atoms);
    let icccm_input_hint = read_wm_hints_input(conn, win, atoms);
    let (supports_wm_take_focus, supports_wm_delete_window) = read_wm_protocols(conn, win, atoms);
    let gtk_frame_extents = read_gtk_frame_extents(conn, win, atoms);
    let strut = read_window_strut(
        conn,
        win,
        atoms,
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );

    let snapshot = X11WindowSnapshot {
        override_redirect: attrs.override_redirect,
        input_only: attrs.class == WindowClass::INPUT_ONLY,
        window_types,
        wm_state,
        transient_for,
        size_hints,
        wm_class_instance: wm_class_instance.clone(),
        wm_class_name: wm_class_name.clone(),
        title: Some(title.clone()),
        icccm_input_hint,
        supports_wm_take_focus,
        supports_wm_delete_window,
        gtk_frame_extents,
    };
    let classification = classify_x11_window_full(&snapshot);
    let (vx, vy, vw, vh) = gtk_frame_extents.inset_outer_rect(
        outer_rect.x,
        outer_rect.y,
        outer_rect.width,
        outer_rect.height,
    );
    let visible_rect = Rect::new(vx, vy, vw, vh);
    let app_id = wm_class_name
        .clone()
        .or_else(|| wm_class_instance.clone())
        .unwrap_or_else(|| format!("x11.pid.{pid}"));
    let app_name = wm_class_instance
        .or(wm_class_name)
        .unwrap_or_else(|| "Unknown".to_owned());

    Ok(InspectedX11Window {
        window: win,
        pid,
        app_id,
        app_name,
        title,
        outer_rect,
        visible_rect,
        map_state: attrs.map_state,
        wm_state_code,
        snapshot,
        classification,
        strut,
    })
}

/// Reads `_NET_WM_NAME` (UTF-8), falling back to legacy `WM_NAME`.
pub fn read_window_name<C: Connection>(conn: &C, win: Window, atoms: &X11Atoms) -> Option<String> {
    if let Some(reply) = conn
        .get_property(
            false,
            win,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            0,
            PROP_MAX_LEN,
        )
        .ok()
        .and_then(|c| c.reply().ok())
    {
        if !reply.value.is_empty() {
            return Some(String::from_utf8_lossy(&reply.value).into_owned());
        }
    }
    let reply = conn
        .get_property(false, win, atoms.WM_NAME, AtomEnum::ANY, 0, PROP_MAX_LEN)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&reply.value).into_owned())
    }
}

/// Reads `_GTK_FRAME_EXTENTS` `[left, right, top, bottom]`.
pub fn read_gtk_frame_extents<C: Connection>(
    conn: &C,
    win: Window,
    atoms: &X11Atoms,
) -> X11GtkFrameExtents {
    let Some(reply) = conn
        .get_property(
            false,
            win,
            atoms._GTK_FRAME_EXTENTS,
            AtomEnum::CARDINAL,
            0,
            4,
        )
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return X11GtkFrameExtents::default();
    };
    let vals: Vec<u32> = reply.value32().map(Iterator::collect).unwrap_or_default();
    if vals.len() == 4 {
        X11GtkFrameExtents::from_cardinals([vals[0], vals[1], vals[2], vals[3]])
    } else {
        X11GtkFrameExtents::default()
    }
}

/// Reads `_NET_WM_STRUT_PARTIAL` (12 cardinals) or falls back to `_NET_WM_STRUT` (4 cardinals).
pub fn read_window_strut<C: Connection>(
    conn: &C,
    win: Window,
    atoms: &X11Atoms,
    root_width: u32,
    root_height: u32,
) -> Option<X11StrutPartial> {
    if let Some(reply) = conn
        .get_property(
            false,
            win,
            atoms._NET_WM_STRUT_PARTIAL,
            AtomEnum::CARDINAL,
            0,
            12,
        )
        .ok()
        .and_then(|c| c.reply().ok())
    {
        let vals: Vec<u32> = reply.value32().map(Iterator::collect).unwrap_or_default();
        if vals.len() == 12 {
            let mut arr = [0u32; 12];
            arr.copy_from_slice(&vals);
            if arr[0] > 0 || arr[1] > 0 || arr[2] > 0 || arr[3] > 0 {
                return Some(X11StrutPartial::from_partial_cardinals(arr));
            }
        }
    }
    if let Some(reply) = conn
        .get_property(false, win, atoms._NET_WM_STRUT, AtomEnum::CARDINAL, 0, 4)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        let vals: Vec<u32> = reply.value32().map(Iterator::collect).unwrap_or_default();
        if vals.len() == 4 && vals.iter().any(|&v| v > 0) {
            return Some(X11StrutPartial::from_legacy_cardinals(
                [vals[0], vals[1], vals[2], vals[3]],
                root_width,
                root_height,
            ));
        }
    }
    None
}

fn read_u32_prop<C: Connection>(conn: &C, win: Window, prop: Atom, prop_type: Atom) -> Option<u32> {
    let reply = conn
        .get_property(false, win, prop, prop_type, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    reply.value32()?.next()
}

fn read_wm_class<C: Connection>(
    conn: &C,
    win: Window,
    atoms: &X11Atoms,
) -> (Option<String>, Option<String>) {
    let Some(reply) = conn
        .get_property(
            false,
            win,
            atoms.WM_CLASS,
            AtomEnum::STRING,
            0,
            PROP_MAX_LEN,
        )
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return (None, None);
    };
    parse_wm_class_bytes(&reply.value)
}

fn parse_wm_class_bytes(raw: &[u8]) -> (Option<String>, Option<String>) {
    // ICCCM §4.1.2.5: `WM_CLASS` is `res_name\0res_class\0`. Split BEFORE filtering empty slices
    // so an empty `res_name` (`\0Firefox\0`) stays `(None, Some("Firefox"))` (`L1`).
    let mut parts = raw.split(|&b| b == 0);
    let instance = parts
        .next()
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned());
    let class = parts
        .next()
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned());
    (instance, class)
}

fn read_window_types<C: Connection>(conn: &C, win: Window, atoms: &X11Atoms) -> Vec<X11WindowType> {
    let Some(reply) = conn
        .get_property(false, win, atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return Vec::new();
    };
    let Some(iter) = reply.value32() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for atom in iter {
        let wt = if atom == atoms._NET_WM_WINDOW_TYPE_DESKTOP {
            X11WindowType::Desktop
        } else if atom == atoms._NET_WM_WINDOW_TYPE_DOCK {
            X11WindowType::Dock
        } else if atom == atoms._NET_WM_WINDOW_TYPE_TOOLBAR {
            X11WindowType::Toolbar
        } else if atom == atoms._NET_WM_WINDOW_TYPE_MENU {
            X11WindowType::Menu
        } else if atom == atoms._NET_WM_WINDOW_TYPE_UTILITY {
            X11WindowType::Utility
        } else if atom == atoms._NET_WM_WINDOW_TYPE_SPLASH {
            X11WindowType::Splash
        } else if atom == atoms._NET_WM_WINDOW_TYPE_DIALOG {
            X11WindowType::Dialog
        } else if atom == atoms._NET_WM_WINDOW_TYPE_DROPDOWN_MENU {
            X11WindowType::DropdownMenu
        } else if atom == atoms._NET_WM_WINDOW_TYPE_POPUP_MENU {
            X11WindowType::PopupMenu
        } else if atom == atoms._NET_WM_WINDOW_TYPE_TOOLTIP {
            X11WindowType::Tooltip
        } else if atom == atoms._NET_WM_WINDOW_TYPE_NOTIFICATION {
            X11WindowType::Notification
        } else if atom == atoms._NET_WM_WINDOW_TYPE_COMBO {
            X11WindowType::Combo
        } else if atom == atoms._NET_WM_WINDOW_TYPE_DND {
            X11WindowType::Dnd
        } else if atom == atoms._NET_WM_WINDOW_TYPE_NORMAL {
            X11WindowType::Normal
        } else {
            let name = conn
                .get_atom_name(atom)
                .ok()
                .and_then(|c| c.reply().ok())
                .map_or_else(
                    || format!("atom:{atom}"),
                    |r| String::from_utf8_lossy(&r.name).into_owned(),
                );
            X11WindowType::Other(name)
        };
        out.push(wt);
    }
    out
}

pub fn read_net_wm_state<C: Connection>(conn: &C, win: Window, atoms: &X11Atoms) -> X11WmState {
    let Some(reply) = conn
        .get_property(false, win, atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return X11WmState::default();
    };
    let mut state = X11WmState::default();
    if let Some(iter) = reply.value32() {
        for atom in iter {
            if atom == atoms._NET_WM_STATE_MODAL {
                state.modal = true;
            } else if atom == atoms._NET_WM_STATE_FULLSCREEN {
                state.fullscreen = true;
            } else if atom == atoms._NET_WM_STATE_HIDDEN {
                state.hidden = true;
            } else if atom == atoms._NET_WM_STATE_SKIP_TASKBAR {
                state.skip_taskbar = true;
            } else if atom == atoms._NET_WM_STATE_SKIP_PAGER {
                state.skip_pager = true;
            } else if atom == atoms._NET_WM_STATE_ABOVE {
                state.above = true;
            } else if atom == atoms._NET_WM_STATE_BELOW {
                state.below = true;
            } else if atom == atoms._NET_WM_STATE_STICKY {
                state.sticky = true;
            } else if atom == atoms._NET_WM_STATE_DEMANDS_ATTENTION {
                state.demands_attention = true;
            }
        }
    }
    state
}

fn read_wm_normal_hints<C: Connection>(conn: &C, win: Window, atoms: &X11Atoms) -> X11SizeHints {
    let Some(reply) = conn
        .get_property(
            false,
            win,
            atoms.WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            0,
            18,
        )
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return X11SizeHints::default();
    };
    let vals: Vec<u32> = reply.value32().map(Iterator::collect).unwrap_or_default();
    parse_wm_size_hints_words(&vals)
}

fn parse_wm_size_hints_words(vals: &[u32]) -> X11SizeHints {
    const P_MIN_SIZE: u32 = 1 << 4;
    const P_MAX_SIZE: u32 = 1 << 5;
    const P_RESIZE_INC: u32 = 1 << 6;
    const P_BASE_SIZE: u32 = 1 << 8;

    let Some(&flags) = vals.first() else {
        return X11SizeHints::default();
    };
    let mut hints = X11SizeHints::default();
    // Per-flag slice checks support legacy 9–10 word `WM_SIZE_HINTS` payloads (`L2`).
    if (flags & P_MIN_SIZE) != 0 && vals.len() >= 7 {
        hints.min_width = Some(vals[5]);
        hints.min_height = Some(vals[6]);
    }
    if (flags & P_MAX_SIZE) != 0 && vals.len() >= 9 {
        hints.max_width = Some(vals[7]);
        hints.max_height = Some(vals[8]);
    }
    if (flags & P_RESIZE_INC) != 0 && vals.len() >= 11 {
        hints.width_inc = Some(vals[9]);
        hints.height_inc = Some(vals[10]);
    }
    if (flags & P_BASE_SIZE) != 0 && vals.len() >= 17 {
        hints.base_width = Some(vals[15]);
        hints.base_height = Some(vals[16]);
    }
    hints
}

fn read_wm_hints_input<C: Connection>(conn: &C, win: Window, atoms: &X11Atoms) -> Option<bool> {
    const INPUT_HINT_FLAG: u32 = 1 << 0;

    let reply = conn
        .get_property(false, win, atoms.WM_HINTS, AtomEnum::WM_HINTS, 0, 9)
        .ok()?
        .reply()
        .ok()?;
    let vals: Vec<u32> = reply.value32()?.collect();
    if vals.len() < 2 {
        return None;
    }
    if (vals[0] & INPUT_HINT_FLAG) != 0 {
        Some(vals[1] != 0)
    } else {
        None
    }
}

pub fn read_wm_protocols<C: Connection>(conn: &C, win: Window, atoms: &X11Atoms) -> (bool, bool) {
    let Some(reply) = conn
        .get_property(false, win, atoms.WM_PROTOCOLS, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return (false, false);
    };
    let mut take_focus = false;
    let mut delete_window = false;
    if let Some(iter) = reply.value32() {
        for atom in iter {
            if atom == atoms.WM_TAKE_FOCUS {
                take_focus = true;
            } else if atom == atoms.WM_DELETE_WINDOW {
                delete_window = true;
            }
        }
    }
    (take_focus, delete_window)
}

/// Sends a mandatory ICCCM §4.1.5 synthetic `ConfigureNotify` to `win` whenever a tiling window's
/// `ConfigureRequest` is rejected or unchanged (`TDD.md §8.2`).
pub fn send_synthetic_configure_notify<C: Connection>(conn: &C, win: Window, outer_rect: Rect) {
    let ev = ConfigureNotifyEvent {
        response_type: x11rb::protocol::xproto::CONFIGURE_NOTIFY_EVENT,
        sequence: 0,
        event: win,
        window: win,
        above_sibling: x11rb::NONE,
        x: clamp_i16(outer_rect.x),
        y: clamp_i16(outer_rect.y),
        width: clamp_u16_dim(outer_rect.width),
        height: clamp_u16_dim(outer_rect.height),
        border_width: 0,
        override_redirect: false,
    };
    let _ = conn.send_event(false, win, EventMask::STRUCTURE_NOTIFY, ev);
}

/// Sets ICCCM `WM_STATE` (`NormalState = 1`, `IconicState = 3`, `WithdrawnState = 0`).
pub fn set_wm_state<C: Connection>(conn: &C, atoms: &X11Atoms, win: Window, state: u32) {
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.WM_STATE,
        atoms.WM_STATE,
        &[state, x11rb::NONE],
    );
}

/// Adds or removes an arbitrary `_NET_WM_STATE_*` atom without disturbing sibling flags.
pub fn set_net_wm_state_atom<C: Connection>(
    conn: &C,
    atoms: &X11Atoms,
    win: Window,
    state_atom: Atom,
    enable: bool,
) {
    let mut current: Vec<Atom> = conn
        .get_property(false, win, atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(Iterator::collect))
        .unwrap_or_default();
    let had = current.contains(&state_atom);
    if enable && !had {
        current.push(state_atom);
    } else if !enable && had {
        current.retain(|&a| a != state_atom);
    } else {
        return;
    }
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_STATE,
        AtomEnum::ATOM,
        &current,
    );
}

/// Adds or removes `_NET_WM_STATE_HIDDEN` in `_NET_WM_STATE` without disturbing other flags.
pub fn set_net_wm_state_hidden<C: Connection>(
    conn: &C,
    atoms: &X11Atoms,
    win: Window,
    hidden: bool,
) {
    set_net_wm_state_atom(conn, atoms, win, atoms._NET_WM_STATE_HIDDEN, hidden);
}

/// Outcome of [`apply_icccm_focus`] distinguishing immediate focus vs. pending `GloballyActive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcccmFocusResult {
    /// Focus was applied synchronously (`Passive`, `LocallyActive`, `None`, or `NoInput` park).
    Immediate(Option<Window>),
    /// `WM_TAKE_FOCUS` was sent to a `GloballyActive` client; await `FocusIn` up to 100 ms (`H3`).
    PendingGloballyActive(Window),
}

/// Result of [`apply_icccm_focus`] paired with the 64-bit X11 sequence number of the
/// `SetInputFocus` / `WM_TAKE_FOCUS` request so stale pre-transition `FocusIn` events are dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedIcccmFocus {
    pub result: IcccmFocusResult,
    pub request_seq: Option<u64>,
}

/// Executes ICCCM §4.1.7 focus transfer across all 4 focus models using a real server timestamp.
///
/// When `target` is `None`, focuses the mapped `INPUT_ONLY` `wm_check_win` (never unmapped ->
/// zero `BadMatch`, `TDD.md §8.2`) and sets `_NET_ACTIVE_WINDOW = NONE`.
/// For `NoInput`, when `park_fallback_if_no_input` is `true` (e.g., outgoing focused window is
/// being unmapped), moves focus to `wm_check_win` to avoid X11 `RevertToPointerRoot` storms (`H3`).
pub fn apply_icccm_focus<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &X11Atoms,
    wm_check_win: Window,
    target: Option<(Window, X11FocusModel)>,
    timestamp: Timestamp,
    park_fallback_if_no_input: bool,
) -> AppliedIcccmFocus {
    let Some((win, model)) = target else {
        let request_seq = conn
            .set_input_focus(InputFocus::POINTER_ROOT, wm_check_win, timestamp)
            .ok()
            .map(|c| c.sequence_number());
        set_net_active_window(conn, root, atoms, x11rb::NONE);
        return AppliedIcccmFocus {
            result: IcccmFocusResult::Immediate(None),
            request_seq,
        };
    };

    match model {
        X11FocusModel::NoInput => {
            let request_seq = if park_fallback_if_no_input {
                let seq = conn
                    .set_input_focus(InputFocus::POINTER_ROOT, wm_check_win, timestamp)
                    .ok()
                    .map(|c| c.sequence_number());
                set_net_active_window(conn, root, atoms, x11rb::NONE);
                seq
            } else {
                None
            };
            AppliedIcccmFocus {
                result: IcccmFocusResult::Immediate(None),
                request_seq,
            }
        }
        X11FocusModel::Passive => {
            let request_seq = conn
                .set_input_focus(InputFocus::POINTER_ROOT, win, timestamp)
                .ok()
                .map(|c| c.sequence_number());
            set_net_active_window(conn, root, atoms, win);
            AppliedIcccmFocus {
                result: IcccmFocusResult::Immediate(Some(win)),
                request_seq,
            }
        }
        X11FocusModel::LocallyActive => {
            let request_seq = conn
                .set_input_focus(InputFocus::POINTER_ROOT, win, timestamp)
                .ok()
                .map(|c| c.sequence_number());
            let _ = send_wm_take_focus(conn, atoms, win, timestamp);
            set_net_active_window(conn, root, atoms, win);
            AppliedIcccmFocus {
                result: IcccmFocusResult::Immediate(Some(win)),
                request_seq,
            }
        }
        X11FocusModel::GloballyActive => {
            let request_seq = send_wm_take_focus(conn, atoms, win, timestamp);
            AppliedIcccmFocus {
                result: IcccmFocusResult::PendingGloballyActive(win),
                request_seq,
            }
        }
    }
}

/// Updates EWMH `_NET_ACTIVE_WINDOW` on `root`.
pub fn set_net_active_window<C: Connection>(conn: &C, root: Window, atoms: &X11Atoms, win: Window) {
    let _ = conn.change_property32(
        PropMode::REPLACE,
        root,
        atoms._NET_ACTIVE_WINDOW,
        AtomEnum::WINDOW,
        &[win],
    );
}

fn send_wm_take_focus<C: Connection>(
    conn: &C,
    atoms: &X11Atoms,
    win: Window,
    timestamp: Timestamp,
) -> Option<u64> {
    let msg = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win,
        type_: atoms.WM_PROTOCOLS,
        data: ClientMessageData::from([atoms.WM_TAKE_FOCUS, timestamp, 0, 0, 0]),
    };
    conn.send_event(false, win, EventMask::NO_EVENT, msg)
        .ok()
        .map(|c| c.sequence_number())
}

/// Closes a client cleanly via ICCCM `WM_DELETE_WINDOW` when supported, or `kill_client` fallback.
pub fn close_x11_window<C: Connection>(
    conn: &C,
    atoms: &X11Atoms,
    win: Window,
    supports_delete: bool,
    timestamp: Timestamp,
) -> bool {
    if supports_delete {
        let msg = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: atoms.WM_PROTOCOLS,
            data: ClientMessageData::from([atoms.WM_DELETE_WINDOW, timestamp, 0, 0, 0]),
        };
        conn.send_event(false, win, EventMask::NO_EVENT, msg)
            .is_ok()
    } else {
        conn.kill_client(win).is_ok()
    }
}

/// Publishes `_NET_CLIENT_LIST` and `_NET_CLIENT_LIST_STACKING` on `root`.
pub fn publish_client_lists<C: Connection>(
    conn: &C,
    root: Window,
    atoms: &X11Atoms,
    windows: &[Window],
) {
    let _ = conn.change_property32(
        PropMode::REPLACE,
        root,
        atoms._NET_CLIENT_LIST,
        AtomEnum::WINDOW,
        windows,
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        root,
        atoms._NET_CLIENT_LIST_STACKING,
        AtomEnum::WINDOW,
        windows,
    );
}

/// Formats `debug-windows` diagnostic string for an X11 window.
#[must_use]
pub fn format_x11_debug_info(info: &InspectedX11Window) -> String {
    format!(
        "x11_window: 0x{:08x}\npid: {}\napp_id: {}\napp_name: {}\ntitle: {}\n\
         outer_rect: {:?}\nvisible_rect: {:?}\nbase_decision: {:?}\neffective_decision: {:?}\n\
         focus_model: {:?}\nwindow_types: {:?}\ngtk_frame_extents: {:?}\nsize_hints: {:?}",
        info.window,
        info.pid,
        info.app_id,
        info.app_name,
        info.title,
        info.outer_rect,
        info.visible_rect,
        info.classification.base_decision,
        info.classification.effective_decision(),
        info.classification.focus_model,
        info.snapshot.window_types,
        info.snapshot.gtk_frame_extents,
        info.snapshot.size_hints,
    )
}

pub(crate) fn restore_map_state(
    reply: Result<x11rb::protocol::xproto::GetWindowAttributesReply, x11rb::errors::ReplyError>,
    summary: &mut RestoreSummary,
) -> Option<MapState> {
    match reply {
        Ok(attrs) => Some(attrs.map_state),
        Err(x11rb::errors::ReplyError::X11Error(e))
            if e.error_kind == x11rb::protocol::ErrorKind::Window =>
        {
            None
        }
        Err(_) => {
            summary.failed += 1;
            None
        }
    }
}

pub(crate) fn map_and_verify(conn: &RustConnection, win: Window) -> bool {
    conn.map_window(win).is_ok_and(|c| c.check().is_ok())
        && conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.map_state == MapState::VIEWABLE)
}

/// Keep the identity check and the mutation in one X server transaction.
pub(crate) struct WindowGrab<'a>(&'a RustConnection);

impl<'a> WindowGrab<'a> {
    pub(crate) fn acquire(conn: &'a RustConnection) -> Option<Self> {
        let cookie = conn.grab_server().ok()?;
        let guard = Self(conn);
        cookie.check().ok()?;
        Some(guard)
    }

    pub(crate) fn verified(
        conn: &'a RustConnection,
        atoms: &X11Atoms,
        win: Window,
        expected: [u32; 4],
    ) -> Option<Self> {
        let guard = Self::acquire(conn)?;
        (read_lifetime(conn, atoms, win) == Ok(Some(expected))).then_some(guard)
    }
}

impl Drop for WindowGrab<'_> {
    fn drop(&mut self) {
        let _ = self.0.ungrab_server();
        let _ = self.0.flush();
    }
}

pub(crate) fn read_lifetime(
    conn: &RustConnection,
    atoms: &X11Atoms,
    win: Window,
) -> Result<Option<[u32; 4]>, ()> {
    let reply = conn
        .get_property(
            false,
            win,
            atoms._AEROGRID_WINDOW_LIFETIME,
            AtomEnum::CARDINAL,
            0,
            4,
        )
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?;
    if reply.type_ == x11rb::NONE {
        return Ok(None);
    }
    if reply.type_ != u32::from(AtomEnum::CARDINAL)
        || reply.format != 32
        || reply.bytes_after != 0
        || reply.value_len != 4
    {
        return Err(());
    }
    let token: [u32; 4] = reply
        .value32()
        .ok_or(())?
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| ())?;
    if token == [0; 4] {
        return Err(());
    }
    Ok(Some(token))
}

pub(crate) fn establish_lifetime(
    conn: &RustConnection,
    atoms: &X11Atoms,
    win: Window,
    fresh: [u32; 4],
) -> Option<[u32; 4]> {
    if let Some(existing) = read_lifetime(conn, atoms, win).ok()? {
        return Some(existing);
    }
    replace_lifetime(conn, atoms, win, fresh)
}

/// Caller holds a server grab. The server-side replacement commits the
/// handoff, even if the checked reply is lost. Require exact readback.
pub(crate) fn replace_lifetime(
    conn: &RustConnection,
    atoms: &X11Atoms,
    win: Window,
    fresh: [u32; 4],
) -> Option<[u32; 4]> {
    if fresh == [0; 4] {
        return None;
    }
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._AEROGRID_WINDOW_LIFETIME,
        AtomEnum::CARDINAL,
        &fresh,
    )
    .ok()?
    .check()
    .ok();
    (read_lifetime(conn, atoms, win) == Ok(Some(fresh))).then_some(fresh)
}

pub(crate) fn set_visibility(
    conn: &RustConnection,
    atoms: &X11Atoms,
    win: Window,
    hidden: bool,
) -> Option<()> {
    let reply = conn
        .get_property(false, win, atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 4096)
        .ok()?
        .reply()
        .ok()?;
    let mut flags = if reply.type_ == x11rb::NONE {
        Vec::new()
    } else if reply.type_ == u32::from(AtomEnum::ATOM) && reply.bytes_after == 0 {
        reply.value32()?.collect::<Vec<_>>()
    } else {
        return None;
    };
    flags.retain(|&flag| flag != atoms._NET_WM_STATE_HIDDEN);
    if hidden {
        flags.push(atoms._NET_WM_STATE_HIDDEN);
    }
    let state = if hidden {
        WM_STATE_ICONIC
    } else {
        WM_STATE_NORMAL
    };
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.WM_STATE,
        atoms.WM_STATE,
        &[state, x11rb::NONE],
    )
    .ok()?
    .check()
    .ok()?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms._NET_WM_STATE,
        AtomEnum::ATOM,
        &flags,
    )
    .ok()?
    .check()
    .ok()
}

#[derive(Clone, Copy)]
pub(crate) enum ReplayAuthority<'a> {
    Standalone,
    Claim(&'a WmOwnership),
    Watchdog(Window),
}

fn redirect_active(conn: &RustConnection, root: Window) -> Option<bool> {
    let attrs = conn.get_window_attributes(root).ok()?.reply().ok()?;
    Some(
        attrs
            .all_event_masks
            .contains(EventMask::SUBSTRUCTURE_REDIRECT),
    )
}

// Pipe EOF and flock can both precede processing the WM's disconnect by X.
// Wait once per watchdog sweep, never while holding a server grab.
fn wait_for_redirect_release(conn: &RustConnection, root: Window) -> bool {
    let deadline = Instant::now() + Duration::from_millis(500);
    let (_tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
    loop {
        match redirect_active(conn, root) {
            Some(false) => return true,
            Some(true) if Instant::now() < deadline => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let _ = rx.recv_timeout(remaining.min(Duration::from_millis(10)));
            }
            _ => return false,
        }
    }
}

/// A union journal includes still-visible candidates. Do not rewrite their
/// properties, but repair partial hides interrupted before `UnmapWindow`.
/// Unknown identity or transport failure must retain the journal.
pub(crate) fn restore_entry(
    conn: &RustConnection,
    atoms: &X11Atoms,
    win: Window,
    entry: &RecoveryEntry,
    summary: &mut RestoreSummary,
    authority: ReplayAuthority<'_>,
) -> bool {
    use x11rb::errors::ReplyError;
    let Some(_guard) = WindowGrab::acquire(conn) else {
        summary.failed += 1;
        return false;
    };
    let authorized = match authority {
        ReplayAuthority::Standalone => true,
        ReplayAuthority::Watchdog(root) => redirect_active(conn, root) == Some(false),
        ReplayAuthority::Claim(o) => conn
            .get_selection_owner(o.wm_selection_atom)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.owner == o.wm_check_win),
    };
    if !authorized {
        summary.failed += 1;
        return false;
    }
    let attrs = conn
        .get_window_attributes(win)
        .map_err(ReplyError::from)
        .and_then(x11rb::cookie::Cookie::reply);
    let Some(map_state) = restore_map_state(attrs, summary) else {
        return false;
    };
    let state = read_u32_prop(conn, win, atoms.WM_STATE, atoms.WM_STATE);
    if state == Some(WM_STATE_WITHDRAWN)
        || (map_state == MapState::VIEWABLE
            && state != Some(WM_STATE_ICONIC)
            && !read_net_wm_state(conn, win, atoms).hidden)
    {
        return false;
    }
    let HideMethod::X11UnmapMarked(expected) = entry.hide_method else {
        summary.failed += 1;
        return false;
    };
    let Ok(Some(actual)) = read_lifetime(conn, atoms, win) else {
        summary.failed += 1;
        return false;
    };
    if actual != expected {
        return false;
    }
    if set_visibility(conn, atoms, win, false).is_none() || !map_and_verify(conn, win) {
        summary.failed += 1;
        return false;
    }
    summary.restored += 1;
    true
}

/// Standalone Layer-2/Layer-4 X11 crash recovery (`TDD.md §10.2`).
///
/// Connects to `display` (or `$DISPLAY`), verifies every surviving `X11Unmap` handle from the WAL
/// via `get_window_attributes`, calls `map_window` + `WM_STATE = NormalState` + clears
/// `_NET_WM_STATE_HIDDEN`, and syncs the connection. Vanished XIDs are skipped cleanly.
#[must_use]
pub fn recover_x11_windows_from_wal(
    display: Option<&str>,
    entries: &[RecoveryEntry],
) -> RestoreSummary {
    recover_standalone(display, entries, false)
}

/// Replay after parent death, fencing a potentially lingering X11 redirect.
#[must_use]
pub fn recover_x11_windows_for_watchdog(
    display: Option<&str>,
    entries: &[RecoveryEntry],
) -> RestoreSummary {
    recover_standalone(display, entries, true)
}

fn recover_standalone(
    display: Option<&str>,
    entries: &[RecoveryEntry],
    watchdog: bool,
) -> RestoreSummary {
    let x11_entries: Vec<&RecoveryEntry> = entries
        .iter()
        .filter(|e| {
            matches!(
                e.hide_method,
                HideMethod::X11Unmap | HideMethod::X11UnmapMarked(_)
            )
        })
        .collect();
    if x11_entries.is_empty() {
        return RestoreSummary::default();
    }
    let Ok((conn, screen_num)) = RustConnection::connect(display) else {
        return RestoreSummary {
            restored: 0,
            failed: x11_entries.len(),
        };
    };
    let Ok(atoms) = intern_all_atoms(&conn) else {
        return RestoreSummary {
            restored: 0,
            failed: x11_entries.len(),
        };
    };

    let root = conn.setup().roots[screen_num].root;
    if watchdog && !wait_for_redirect_release(&conn, root) {
        return RestoreSummary {
            failed: x11_entries.len(),
            ..RestoreSummary::default()
        };
    }
    let mut summary = RestoreSummary::default();
    for entry in x11_entries {
        let Ok(win) = u32::try_from(entry.handle.0) else {
            summary.failed += 1;
            continue;
        };
        let authority = if watchdog {
            ReplayAuthority::Watchdog(root)
        } else {
            ReplayAuthority::Standalone
        };
        restore_entry(&conn, &atoms, win, entry, &mut summary, authority);
    }
    let _ = conn.flush();
    summary
}

/// Converts a `PlatformWindowHandle` into an X11 `Window` (`u32`).
#[must_use]
pub fn handle_to_x11_window(handle: PlatformWindowHandle) -> Option<Window> {
    u32::try_from(handle.0).ok().filter(|&w| w != 0)
}

/// Helper checking whether a window's classification should be adopted/managed.
#[must_use]
pub const fn is_managed_decision(decision: WindowDecision) -> bool {
    decision.is_managed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_transport_loss_is_not_a_vanished_window() {
        let mut summary = RestoreSummary::default();
        let lost = x11rb::errors::ConnectionError::IoError(std::io::ErrorKind::BrokenPipe.into());
        assert_eq!(restore_map_state(Err(lost.into()), &mut summary), None);
        assert_eq!(summary.failed, 1);
        assert!(!summary.all_restored());
    }

    #[test]
    fn wm_class_preserves_empty_instance_slot() {
        assert_eq!(
            parse_wm_class_bytes(b"\0Firefox\0"),
            (None, Some("Firefox".to_owned()))
        );
        assert_eq!(
            parse_wm_class_bytes(b"Navigator\0Firefox\0"),
            (Some("Navigator".to_owned()), Some("Firefox".to_owned()))
        );
        assert_eq!(parse_wm_class_bytes(b""), (None, None));
    }

    #[test]
    fn legacy_short_wm_size_hints_parse_per_flag() {
        // 9-word legacy WM_SIZE_HINTS carrying PMinSize | PMaxSize without resize increments.
        let words = [(1u32 << 4) | (1u32 << 5), 0, 0, 0, 0, 400, 300, 400, 300];
        let hints = parse_wm_size_hints_words(&words);
        assert_eq!(hints.min_width, Some(400));
        assert_eq!(hints.min_height, Some(300));
        assert_eq!(hints.max_width, Some(400));
        assert_eq!(hints.max_height, Some(300));
        assert_eq!(hints.width_inc, None);
    }

    #[test]
    fn saturating_coordinate_clamps_never_wrap_to_zero() {
        assert_eq!(clamp_i16(-100_000), i16::MIN);
        assert_eq!(clamp_i16(100_000), i16::MAX);
        assert_eq!(clamp_u16_dim(-50), 1);
        assert_eq!(clamp_u16_dim(0), 1);
        assert_eq!(clamp_u16_dim(100_000), u16::MAX);
    }

    #[test]
    fn proc_stat_start_time_handles_spaces_and_parens_in_comm() {
        let sample = "4242 (my (app) name) S 1 4242 4242 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 4 0 987654321 12345 678";
        assert_eq!(parse_proc_stat_start_time(sample), Some(987_654_321));
    }
}
