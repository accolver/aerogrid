//! `RandR` 1.5 monitor discovery, `Xft.dpi` scaling, and root-relative EWMH strut work-area
//! computation (`TDD.md §8.2`).

use aero_classify::x11::{
    X11Rect, X11StrutPartial, compute_monitor_work_area, parse_xft_dpi_scale,
};
use aero_platform::{CoordSpace, MonitorInfo, Rect};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as RandrExt, NotifyMask};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as XprotoExt, Screen};

use crate::atoms::X11Atoms;

/// Enables `RandR` screen/output/CRTC hotplug notifications on `root`.
pub fn select_randr_events<C: Connection>(conn: &C, root: u32) -> bool {
    conn.randr_select_input(
        root,
        NotifyMask::SCREEN_CHANGE | NotifyMask::OUTPUT_CHANGE | NotifyMask::CRTC_CHANGE,
    )
    .is_ok()
}

/// Queries live active `RandR` 1.5 monitors (`randr::get_monitors(root, true)`), applies `Xft.dpi`
/// physical scale, and subtracts root-relative dock struts (`_NET_WM_STRUT_PARTIAL` /
/// `_NET_WM_STRUT`) into each monitor's `work_area`.
pub fn query_monitors<C: Connection>(
    conn: &C,
    screen: &Screen,
    atoms: &X11Atoms,
    dock_struts: &[X11StrutPartial],
) -> Vec<MonitorInfo> {
    let root = screen.root;
    // Query live root geometry so RandR hotplugs expanding/shrinking the virtual screen compute
    // right/bottom struts against current dimensions rather than stale startup Setup dimensions (`H7`).
    let (root_w, root_h) = conn
        .get_geometry(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or(
            (
                u32::from(screen.width_in_pixels),
                u32::from(screen.height_in_pixels),
            ),
            |g| (u32::from(g.width), u32::from(g.height)),
        );
    let scale_factor = read_xft_dpi_scale(conn, root, atoms);

    let mut monitors = query_randr_monitors(conn, root, root_w, root_h, scale_factor, dock_struts)
        .unwrap_or_default();

    if monitors.is_empty() {
        let rect = X11Rect::new(
            0,
            0,
            i32::try_from(root_w).unwrap_or(i32::from(screen.width_in_pixels)),
            i32::try_from(root_h).unwrap_or(i32::from(screen.height_in_pixels)),
        );
        let work = compute_monitor_work_area(rect, root_w, root_h, dock_struts);
        monitors.push(MonitorInfo {
            id: "x11-screen-0".to_owned(),
            name: "X11 Screen 0".to_owned(),
            is_primary: true,
            rect: Rect::new(rect.x, rect.y, rect.width, rect.height),
            work_area: Rect::new(work.x, work.y, work.width, work.height),
            coord_space: CoordSpace::Physical,
            scale_factor,
            appkit_screen_index: None,
            tiling_height_inset: 0,
        });
    }

    if !monitors.iter().any(|m| m.is_primary) {
        if let Some(first) = monitors.first_mut() {
            first.is_primary = true;
        }
    }

    // Deterministic left-to-right, top-to-bottom ordering matching AeroSpace monitor sorting.
    monitors.sort_by_key(|m| (m.rect.x, m.rect.y, m.id.clone()));
    monitors
}

fn query_randr_monitors<C: Connection>(
    conn: &C,
    root: u32,
    root_w: u32,
    root_h: u32,
    scale_factor: f64,
    dock_struts: &[X11StrutPartial],
) -> Option<Vec<MonitorInfo>> {
    let reply = conn.randr_get_monitors(root, true).ok()?.reply().ok()?;
    let mut out = Vec::with_capacity(reply.monitors.len());
    for (idx, mon) in reply.monitors.into_iter().enumerate() {
        if mon.width == 0 || mon.height == 0 {
            continue;
        }
        let name = conn
            .get_atom_name(mon.name)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| String::from_utf8(r.name).ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("RANDR-{idx}"));
        let rect = X11Rect::new(
            i32::from(mon.x),
            i32::from(mon.y),
            i32::from(mon.width),
            i32::from(mon.height),
        );
        let work = compute_monitor_work_area(rect, root_w, root_h, dock_struts);
        out.push(MonitorInfo {
            id: name.clone(),
            name,
            is_primary: mon.primary,
            rect: Rect::new(rect.x, rect.y, rect.width, rect.height),
            work_area: Rect::new(work.x, work.y, work.width, work.height),
            coord_space: CoordSpace::Physical,
            scale_factor,
            appkit_screen_index: None,
            tiling_height_inset: 0,
        });
    }
    Some(out)
}

fn read_xft_dpi_scale<C: Connection>(conn: &C, root: u32, atoms: &X11Atoms) -> f64 {
    let Ok(cookie) = conn.get_property(
        false,
        root,
        atoms.RESOURCE_MANAGER,
        AtomEnum::STRING,
        0,
        65_536,
    ) else {
        return 1.0;
    };
    let Ok(reply) = cookie.reply() else {
        return 1.0;
    };
    let text = String::from_utf8_lossy(&reply.value);
    parse_xft_dpi_scale(&text)
}
