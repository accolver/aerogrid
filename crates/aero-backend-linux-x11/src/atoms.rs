//! Bulk-interned ICCCM, EWMH, Motif, GTK, and internal wakeup X11 atoms (`TDD.md §8.2`).

// X11 EWMH atoms legitimately start with `_NET_*`, `_GTK_*`, `_MOTIF_*`.
#![allow(clippy::pub_underscore_fields)]

use x11rb::atom_manager;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::xproto::{Atom, ConnectionExt};

atom_manager! {
    pub X11Atoms: X11AtomsCookie {
        // ICCCM core
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        WM_TAKE_FOCUS,
        WM_STATE,
        WM_CHANGE_STATE,
        WM_CLASS,
        WM_NAME,
        WM_TRANSIENT_FOR,
        WM_HINTS,
        WM_NORMAL_HINTS,
        MANAGER,
        UTF8_STRING,
        RESOURCE_MANAGER,

        // Motif / GTK client-side decorations
        _MOTIF_WM_HINTS,
        _GTK_FRAME_EXTENTS,

        // Internal wakeup & real-timestamp probe
        _AERO_WAKEUP,
        _AERO_TIMESTAMP,
        _AEROGRID_WINDOW_LIFETIME,

        // EWMH root & client properties
        _NET_SUPPORTED,
        _NET_SUPPORTING_WM_CHECK,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
        _NET_ACTIVE_WINDOW,
        _NET_CURRENT_DESKTOP,
        _NET_NUMBER_OF_DESKTOPS,
        _NET_DESKTOP_NAMES,
        _NET_WM_DESKTOP,
        _NET_WORKAREA,
        _NET_CLOSE_WINDOW,
        _NET_WM_MOVERESIZE,

        // EWMH window types
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_TOOLBAR,
        _NET_WM_WINDOW_TYPE_MENU,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WM_WINDOW_TYPE_SPLASH,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
        _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_TOOLTIP,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
        _NET_WM_WINDOW_TYPE_COMBO,
        _NET_WM_WINDOW_TYPE_DND,
        _NET_WM_WINDOW_TYPE_NORMAL,

        // EWMH window states
        _NET_WM_STATE,
        _NET_WM_STATE_MODAL,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_STATE_ABOVE,
        _NET_WM_STATE_BELOW,
        _NET_WM_STATE_STICKY,
        _NET_WM_STATE_DEMANDS_ATTENTION,

        // EWMH struts
        _NET_WM_STRUT,
        _NET_WM_STRUT_PARTIAL,
    }
}

impl X11Atoms {
    /// Returns the list of EWMH atoms actively supported & published via `_NET_SUPPORTED` on root.
    ///
    /// Includes `_NET_WORKAREA` strictly when `include_workarea` is `true` (single-monitor setups,
    /// matching i3 parity `H1`).
    #[must_use]
    pub fn supported_ewmh_atoms(&self, include_workarea: bool) -> Vec<Atom> {
        let mut atoms = vec![
            self._NET_SUPPORTED,
            self._NET_SUPPORTING_WM_CHECK,
            self._NET_WM_NAME,
            self._NET_WM_PID,
            self._NET_CLIENT_LIST,
            self._NET_CLIENT_LIST_STACKING,
            self._NET_ACTIVE_WINDOW,
            self._NET_NUMBER_OF_DESKTOPS,
            self._NET_DESKTOP_NAMES,
            self._NET_CURRENT_DESKTOP,
            self._NET_WM_DESKTOP,
            self._NET_CLOSE_WINDOW,
            self._NET_WM_MOVERESIZE,
            self._NET_WM_WINDOW_TYPE,
            self._NET_WM_WINDOW_TYPE_DESKTOP,
            self._NET_WM_WINDOW_TYPE_DOCK,
            self._NET_WM_WINDOW_TYPE_TOOLBAR,
            self._NET_WM_WINDOW_TYPE_MENU,
            self._NET_WM_WINDOW_TYPE_UTILITY,
            self._NET_WM_WINDOW_TYPE_SPLASH,
            self._NET_WM_WINDOW_TYPE_DIALOG,
            self._NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
            self._NET_WM_WINDOW_TYPE_POPUP_MENU,
            self._NET_WM_WINDOW_TYPE_TOOLTIP,
            self._NET_WM_WINDOW_TYPE_NOTIFICATION,
            self._NET_WM_WINDOW_TYPE_COMBO,
            self._NET_WM_WINDOW_TYPE_DND,
            self._NET_WM_WINDOW_TYPE_NORMAL,
            self._NET_WM_STATE,
            self._NET_WM_STATE_MODAL,
            self._NET_WM_STATE_FULLSCREEN,
            self._NET_WM_STATE_HIDDEN,
            self._NET_WM_STATE_SKIP_TASKBAR,
            self._NET_WM_STATE_SKIP_PAGER,
            self._NET_WM_STATE_ABOVE,
            self._NET_WM_STATE_BELOW,
            self._NET_WM_STATE_STICKY,
            self._NET_WM_STATE_DEMANDS_ATTENTION,
            self._NET_WM_STRUT,
            self._NET_WM_STRUT_PARTIAL,
            self._GTK_FRAME_EXTENTS,
        ];
        if include_workarea {
            atoms.push(self._NET_WORKAREA);
        }
        atoms
    }
}

/// Interns the per-screen ICCCM §2.8 Manager Selection atom (`WM_S{screen_num}`).
pub fn intern_wm_selection_atom<C: Connection>(
    conn: &C,
    screen_num: usize,
) -> Result<Atom, ReplyError> {
    let name = format!("WM_S{screen_num}");
    conn.intern_atom(false, name.as_bytes())
        .map_err(ReplyError::ConnectionError)?
        .reply()
        .map(|r| r.atom)
}

/// Interns all core atoms in a single pipelined round-trip.
pub fn intern_all_atoms<C: Connection>(conn: &C) -> Result<X11Atoms, ReplyError> {
    X11Atoms::new(conn)
        .map_err(|err: ConnectionError| ReplyError::ConnectionError(err))?
        .reply()
}
