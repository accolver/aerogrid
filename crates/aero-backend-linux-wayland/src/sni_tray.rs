//! Direct pure-`zbus` KDE `org.kde.StatusNotifierItem` + `com.canonical.dbusmenu` system tray
//! implementation (`TDD.md §8.3`, `R2-H1` — zero `ksni` / `Unlicense` dependency!).
//!
//! Exports:
//! - `/StatusNotifierItem` (`org.kde.StatusNotifierItem`) with big-endian ARGB32 `IconPixmap`
//! - `/MenuBar` (`com.canonical.dbusmenu`) with dynamic workspace/mode items forwarding menu
//!   activations from the current Plasma owner to `PlatformEvent::TrayAction`
//! - Watches `org.freedesktop.DBus.NameOwnerChanged` for `org.kde.StatusNotifierWatcher` so Plasma
//!   panel restarts automatically re-register the tray icon!

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_lite::StreamExt;
use tokio::task::JoinHandle;
use zbus::fdo::{self, DBusProxy};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, Proxy, interface};

use aero_platform::{PlatformEvent, SimInstant, TrayAction, TrayMenuState};

/// Object path exported for `org.kde.StatusNotifierItem`.
pub const SNI_OBJECT_PATH: &str = "/StatusNotifierItem";
/// Object path exported for `com.canonical.dbusmenu`.
pub const DBUSMENU_OBJECT_PATH: &str = "/MenuBar";
/// Well-known D-Bus name of the `StatusNotifierWatcher` (parameterized in tests).
pub const SNI_WATCHER_BUS_NAME: &str = "org.kde.StatusNotifierWatcher";

// The watcher runs in kded, not the panel. Check the exact connection (even
// another connection in the same process is not the role owner). Do the owner
// lookup last, with no cached decision or further awaits before dispatch.
async fn authorize_plasma(conn: &Connection, header: &Header<'_>) -> fdo::Result<()> {
    let denied = || fdo::Error::AccessDenied("current Plasma panel required".into());
    let sender = header.sender().ok_or_else(denied)?;
    tokio::time::timeout(Duration::from_millis(500), async {
        let bus = DBusProxy::builder(conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(|_| denied())?;
        let uid = bus
            .get_connection_unix_user(BusName::from(sender.clone()))
            .await
            .map_err(|_| denied())?;
        if uid != rustix::process::geteuid().as_raw() {
            return Err(denied());
        }
        let role = BusName::try_from("org.kde.plasmashell").map_err(|_| denied())?;
        let owner = bus.get_name_owner(role).await.map_err(|_| denied())?;
        if owner.as_str() != sender.as_str() {
            return Err(denied());
        }
        Ok(())
    })
    .await
    .map_err(|_| denied())?
}

/// Fixed menu IDs for `com.canonical.dbusmenu`.
const MENU_ID_ROOT: i32 = 0;
const MENU_ID_EXIT_MODE: i32 = 1;
const MENU_ID_TOGGLE_ENABLE: i32 = 2;
const MENU_ID_RELOAD: i32 = 3;
const MENU_ID_RECOVER: i32 = 4;
const MENU_ID_QUIT: i32 = 5;
const MENU_ID_WAL_WARNING: i32 = 6;
const MENU_ID_LOGIN_WARNING: i32 = 7;
const MENU_ID_WORKSPACE_HEADER: i32 = 8;
const MENU_ID_SEP_MODE: i32 = 10;
const MENU_ID_SEP_WARNINGS: i32 = 11;
const MENU_ID_SEP_WORKSPACES: i32 = 12;
const MENU_ID_SEP_QUIT: i32 = 13;
const MENU_ID_WORKSPACE_BASE: i32 = 100;

/// Canonical `com.canonical.dbusmenu` layout node tuple `(id, props, children)`.
pub type DbusMenuNode = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

#[derive(Debug, Default)]
struct SharedTrayData {
    state: TrayMenuState,
    revision: u32,
    workspace_by_id: HashMap<i32, String>,
}

/// Returns a 5x7 monochrome glyph bitmap (7 rows of 5-bit masks, MSB = leftmost pixel).
#[allow(clippy::too_many_lines)]
const fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        _ => [
            0b01110, 0b10001, 0b00010, 0b00100, 0b00100, 0b00000, 0b00100,
        ],
    }
}

/// Renders a 24x24 big-endian ARGB32 workspace badge (`1`, `2`, `A`, ...) matching the macOS
/// menu-bar workspace indicator.
#[must_use]
pub fn render_workspace_badge_argb32(
    label: &str,
    mode_active: bool,
    enabled: bool,
) -> Vec<(i32, i32, Vec<u8>)> {
    const W: usize = 24;
    const H: usize = 24;
    let mut buf = vec![0u8; W * H * 4];
    let bg: [u8; 4] = if mode_active {
        [0xFF, 0x25, 0x63, 0xEB] // accent blue when in non-main mode
    } else if !enabled {
        [0xE0, 0x3A, 0x3F, 0x47] // muted gray when disabled
    } else {
        [0xFF, 0x1E, 0x24, 0x2B] // crisp dark pill
    };
    let border: [u8; 4] = if mode_active {
        [0xFF, 0x93, 0xC5, 0xFD]
    } else {
        [0xFF, 0x52, 0x5D, 0x6A]
    };
    let fg: [u8; 4] = if enabled {
        [0xFF, 0xF8, 0xFA, 0xFC]
    } else {
        [0xFF, 0x94, 0xA3, 0xB8]
    };

    // Draw rounded 22x22 badge centered in 24x24.
    for y in 1..23 {
        for x in 1..23 {
            let corner = (x == 1 || x == 22) && (y == 1 || y == 22);
            if corner {
                continue;
            }
            let is_border = x == 1 || x == 22 || y == 1 || y == 22;
            let px = if is_border { border } else { bg };
            let idx = (y * W + x) * 4;
            buf[idx..idx + 4].copy_from_slice(&px);
        }
    }

    let trimmed = label.trim();
    let chars: Vec<char> = if trimmed.is_empty() {
        vec!['1']
    } else {
        trimmed
            .chars()
            .take(3)
            .map(|c| c.to_ascii_uppercase())
            .collect()
    };
    let scale = if chars.len() == 1 { 2 } else { 1 };
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let gap = usize::from(chars.len() > 1);
    let total_w = chars.len() * glyph_w + (chars.len().saturating_sub(1)) * gap;
    let start_x = (W.saturating_sub(total_w)) / 2;
    let start_y = (H.saturating_sub(glyph_h)) / 2;

    for (ci, ch) in chars.iter().enumerate() {
        let rows = glyph_5x7(*ch);
        let ox = start_x + ci * (glyph_w + gap);
        for (ry, &mask) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (mask & (1 << (4 - rx))) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = ox + rx * scale + sx;
                            let py = start_y + ry * scale + sy;
                            if px < W && py < H {
                                let idx = (py * W + px) * 4;
                                buf[idx..idx + 4].copy_from_slice(&fg);
                            }
                        }
                    }
                }
            }
        }
    }

    vec![(24, 24, buf)]
}

/// Big-endian ARGB32 16x16 `AeroGrid` 2x2 tiling grid icon (`(width, height, bytes)`).
#[must_use]
pub fn aerogrid_argb32_icon_16x16() -> Vec<(i32, i32, Vec<u8>)> {
    const W: usize = 16;
    const H: usize = 16;
    let mut buf = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let in_tile = ((1..=6).contains(&x) || (9..=14).contains(&x))
                && ((1..=6).contains(&y) || (9..=14).contains(&y));
            if in_tile {
                let idx = (y * W + x) * 4;
                // Network byte order (big-endian) ARGB32: opaque soft-white tiles
                buf[idx] = 0xFF; // A
                buf[idx + 1] = 0xE8; // R
                buf[idx + 2] = 0xEE; // G
                buf[idx + 3] = 0xF5; // B
            }
        }
    }
    vec![(16, 16, buf)]
}

struct StatusNotifierItemIface {
    shared: Arc<Mutex<SharedTrayData>>,
    event_sink: Arc<dyn Fn(PlatformEvent) + Send + Sync>,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
#[allow(clippy::unused_self, clippy::used_underscore_binding)]
impl StatusNotifierItemIface {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "SystemServices"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "aerogrid"
    }

    #[zbus(property)]
    fn title(&self) -> String {
        let guard = match self.shared.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let ws = if guard.state.active_workspace.is_empty() {
            "1"
        } else {
            guard.state.active_workspace.as_str()
        };
        match guard.state.active_mode.as_deref() {
            Some(mode) if mode != "main" => format!("AeroGrid ({ws} [{mode}])"),
            _ if !guard.state.enabled => format!("AeroGrid ({ws} [off])"),
            _ => format!("AeroGrid ({ws})"),
        }
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "Active"
    }

    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let guard = match self.shared.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let ws = if guard.state.active_workspace.is_empty() {
            "1"
        } else {
            guard.state.active_workspace.as_str()
        };
        let mode_active = guard
            .state
            .active_mode
            .as_deref()
            .is_some_and(|m| m != "main");
        render_workspace_badge_argb32(ws, mode_active, guard.state.enabled)
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str_unchecked(DBUSMENU_OBJECT_PATH)
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }

    async fn activate(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        x: i32,
        y: i32,
    ) -> fdo::Result<()> {
        let _ = (x, y);
        authorize_plasma(conn, &header).await?;
        if self.shared.lock().map_or(true, |g| g.state.read_only) {
            return Err(fdo::Error::AccessDenied("read-only session".into()));
        }
        (self.event_sink)(PlatformEvent::TrayAction {
            action: TrayAction::ToggleEnable,
            at: (self.clock_now)(),
        });
        Ok(())
    }

    fn secondary_activate(&self, x: i32, y: i32) {
        let _ = (x, y);
    }

    fn context_menu(&self, x: i32, y: i32) {
        let _ = (x, y);
    }

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

struct DbusMenuIface {
    shared: Arc<Mutex<SharedTrayData>>,
    event_sink: Arc<dyn Fn(PlatformEvent) + Send + Sync>,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
}

fn owned_str(s: &str) -> OwnedValue {
    Value::from(s)
        .try_to_owned()
        .unwrap_or_else(|_| OwnedValue::from(0i32))
}

fn make_menu_item_props(label: &str, enabled: bool) -> HashMap<String, OwnedValue> {
    let mut props: HashMap<String, OwnedValue> = HashMap::new();
    props.insert("label".to_owned(), owned_str(label));
    props.insert("enabled".to_owned(), OwnedValue::from(enabled));
    props.insert("visible".to_owned(), OwnedValue::from(true));
    props
}

fn make_checkable_item_props(
    label: &str,
    enabled: bool,
    checked: bool,
) -> HashMap<String, OwnedValue> {
    let mut props = make_menu_item_props(label, enabled);
    props.insert("toggle-type".to_owned(), owned_str("checkmark"));
    props.insert(
        "toggle-state".to_owned(),
        OwnedValue::from(if checked { 1i32 } else { 0i32 }),
    );
    props
}

fn make_separator_props() -> HashMap<String, OwnedValue> {
    let mut props: HashMap<String, OwnedValue> = HashMap::new();
    props.insert("type".to_owned(), owned_str("separator"));
    props.insert("visible".to_owned(), OwnedValue::from(true));
    props
}

fn filter_props(
    props: HashMap<String, OwnedValue>,
    property_names: &[String],
) -> HashMap<String, OwnedValue> {
    if property_names.is_empty() {
        return props;
    }
    props
        .into_iter()
        .filter(|(k, _)| property_names.iter().any(|wanted| wanted == k))
        .collect()
}

fn build_menu_entries(guard: &mut SharedTrayData) -> Vec<(i32, HashMap<String, OwnedValue>)> {
    guard.workspace_by_id.clear();
    let mut items: Vec<(i32, HashMap<String, OwnedValue>)> = Vec::new();
    let interactive = guard.state.enabled && !guard.state.read_only;

    // 1. Prominent top escape hatch when in a non-main binding mode (mirrors macOS tray).
    if guard.state.enabled {
        if let Some(mode) = guard.state.active_mode.as_deref() {
            if mode != "main" {
                items.push((
                    MENU_ID_EXIT_MODE,
                    make_menu_item_props(
                        &format!("Exit '{mode}' mode -> main"),
                        !guard.state.read_only,
                    ),
                ));
                items.push((MENU_ID_SEP_MODE, make_separator_props()));
            }
        }
    }

    // 2. Active health warnings (read-only informational rows).
    let mut any_warning = false;
    if let Some(warn) = guard.state.wal_warning.as_deref() {
        items.push((
            MENU_ID_WAL_WARNING,
            make_menu_item_props(&format!("WAL warning: {warn}"), false),
        ));
        any_warning = true;
    }
    if let Some(warn) = guard.state.login_item_warning.as_deref() {
        items.push((MENU_ID_LOGIN_WARNING, make_menu_item_props(warn, false)));
        any_warning = true;
    }
    if any_warning {
        items.push((MENU_ID_SEP_WARNINGS, make_separator_props()));
    }

    // 3. Workspaces list with active header and native checkmark (mirrors macOS tray).
    let active_ws = if guard.state.active_workspace.is_empty() {
        "1".to_owned()
    } else {
        guard.state.active_workspace.clone()
    };
    items.push((
        MENU_ID_WORKSPACE_HEADER,
        make_menu_item_props(&format!("Workspace: {active_ws}"), false),
    ));
    let workspaces = guard.state.workspaces.clone();
    for (idx, ws) in workspaces.into_iter().enumerate() {
        let item_id = MENU_ID_WORKSPACE_BASE + i32::try_from(idx).unwrap_or(0);
        let is_cur = ws == active_ws;
        let label = format!("  {ws}");
        guard.workspace_by_id.insert(item_id, ws);
        items.push((
            item_id,
            make_checkable_item_props(&label, interactive, is_cur),
        ));
    }

    items.push((MENU_ID_SEP_WORKSPACES, make_separator_props()));

    // 4. Operational controls (mirrors macOS tray).
    items.push((
        MENU_ID_TOGGLE_ENABLE,
        make_checkable_item_props("Enabled", !guard.state.read_only, guard.state.enabled),
    ));
    items.push((
        MENU_ID_RELOAD,
        make_menu_item_props("Reload Config", interactive),
    ));
    items.push((
        MENU_ID_RECOVER,
        make_menu_item_props("Recover Windows", !guard.state.read_only),
    ));

    items.push((MENU_ID_SEP_QUIT, make_separator_props()));

    items.push((MENU_ID_QUIT, make_menu_item_props("Quit AeroGrid", true)));
    items
}

#[interface(name = "com.canonical.dbusmenu")]
#[allow(clippy::unused_self, clippy::used_underscore_binding)]
impl DbusMenuIface {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }

    #[allow(clippy::needless_pass_by_value)]
    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> (u32, DbusMenuNode) {
        let mut guard = match self.shared.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let entries = build_menu_entries(&mut guard);

        if parent_id != MENU_ID_ROOT {
            if let Some((id, props)) = entries.into_iter().find(|(id, _)| *id == parent_id) {
                return (
                    guard.revision,
                    (id, filter_props(props, &property_names), Vec::new()),
                );
            }
            return (guard.revision, (parent_id, HashMap::new(), Vec::new()));
        }

        let children: Vec<OwnedValue> = if recursion_depth == 0 {
            Vec::new()
        } else {
            entries
                .into_iter()
                .map(|(id, props)| {
                    let node: DbusMenuNode = (id, filter_props(props, &property_names), Vec::new());
                    Value::from(node)
                        .try_to_owned()
                        .unwrap_or_else(|_| OwnedValue::from(0i32))
                })
                .collect()
        };

        let mut root_props = HashMap::new();
        root_props.insert("children-display".to_owned(), owned_str("submenu"));
        (
            guard.revision,
            (
                MENU_ID_ROOT,
                filter_props(root_props, &property_names),
                children,
            ),
        )
    }

    #[allow(clippy::needless_pass_by_value)]
    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let mut guard = match self.shared.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let entries = build_menu_entries(&mut guard);
        entries
            .into_iter()
            .filter(|(id, _)| ids.is_empty() || ids.contains(id))
            .map(|(id, props)| (id, filter_props(props, &property_names)))
            .collect()
    }

    async fn event(
        &self,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
        id: i32,
        event_id: &str,
        data: Value<'_>,
        timestamp: u32,
    ) -> fdo::Result<()> {
        let _ = (data, timestamp);
        if event_id != "clicked" {
            return Ok(());
        }
        authorize_plasma(conn, &header).await?;
        if id != MENU_ID_QUIT && self.shared.lock().map_or(true, |g| g.state.read_only) {
            return Err(fdo::Error::AccessDenied("read-only session".into()));
        }
        let action = match id {
            MENU_ID_EXIT_MODE => Some(TrayAction::ExitModeToMain),
            MENU_ID_TOGGLE_ENABLE => Some(TrayAction::ToggleEnable),
            MENU_ID_RELOAD => Some(TrayAction::ReloadConfig),
            MENU_ID_RECOVER => Some(TrayAction::RecoverWindows),
            MENU_ID_QUIT => Some(TrayAction::Quit),
            other => self
                .shared
                .lock()
                .ok()
                .and_then(|g| g.workspace_by_id.get(&other).cloned())
                .map(TrayAction::SwitchWorkspace),
        };
        if let Some(action) = action {
            (self.event_sink)(PlatformEvent::TrayAction {
                action,
                at: (self.clock_now)(),
            });
        }
        Ok(())
    }

    fn about_to_show(&self, id: i32) -> bool {
        let _ = id;
        false
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

/// Live handle to the exported `org.kde.StatusNotifierItem` + `com.canonical.dbusmenu` service.
pub struct SniTrayHandle {
    conn: Connection,
    shared: Arc<Mutex<SharedTrayData>>,
    watcher_task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SniTrayHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SniTrayHandle").finish_non_exhaustive()
    }
}

impl SniTrayHandle {
    /// Exports `/StatusNotifierItem` and `/MenuBar` on `conn`. Register with
    /// `watcher_bus_name` asynchronously at startup and after watcher restarts.
    pub async fn start(
        conn: Connection,
        watcher_bus_name: String,
        read_only: bool,
        event_sink: Arc<dyn Fn(PlatformEvent) + Send + Sync>,
        clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
    ) -> Result<Self, String> {
        let shared = Arc::new(Mutex::new(SharedTrayData {
            state: TrayMenuState {
                read_only,
                ..TrayMenuState::default()
            },
            revision: 1,
            workspace_by_id: HashMap::new(),
        }));

        let sni = StatusNotifierItemIface {
            shared: Arc::clone(&shared),
            event_sink: Arc::clone(&event_sink),
            clock_now: Arc::clone(&clock_now),
        };
        let menu = DbusMenuIface {
            shared: Arc::clone(&shared),
            event_sink,
            clock_now,
        };

        conn.object_server()
            .at(SNI_OBJECT_PATH, sni)
            .await
            .map_err(|err| format!("failed exporting StatusNotifierItem: {err}"))?;
        conn.object_server()
            .at(DBUSMENU_OBJECT_PATH, menu)
            .await
            .map_err(|err| format!("failed exporting dbusmenu: {err}"))?;

        // Never wait for the watcher on the daemon startup path after
        // exporting Quit. Subscribe before registering to cover replacement.
        let watch_conn = conn.clone();
        let watcher_task = tokio::spawn(async move {
            let Ok(dbus) = DBusProxy::new(&watch_conn).await else {
                return;
            };
            let Ok(mut stream) = dbus.receive_name_owner_changed().await else {
                return;
            };
            let register = || {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    register_with_watcher(&watch_conn, &watcher_bus_name),
                )
            };
            let _ = register().await;
            while let Some(sig) = stream.next().await {
                let Ok(args) = sig.args() else {
                    continue;
                };
                if args.name().as_str() == watcher_bus_name
                    && args.new_owner().as_ref().is_some_and(|o| !o.is_empty())
                {
                    let _ = register().await;
                }
            }
        });

        Ok(Self {
            conn,
            shared,
            watcher_task: Some(watcher_task),
        })
    }

    /// Updates tray state and emits `NewTitle` + `LayoutUpdated` signals asynchronously.
    pub async fn update_state(&self, mut next: TrayMenuState) {
        let rev = {
            let mut guard = match self.shared.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            // Read-only is a session policy, not a mutable UI preference.
            next.read_only = guard.state.read_only;
            guard.state = next;
            guard.revision = guard.revision.saturating_add(1);
            guard.revision
        };
        if let Ok(iface_ref) = self
            .conn
            .object_server()
            .interface::<_, StatusNotifierItemIface>(SNI_OBJECT_PATH)
            .await
        {
            let _ = StatusNotifierItemIface::new_title(iface_ref.signal_emitter()).await;
            let _ = StatusNotifierItemIface::new_icon(iface_ref.signal_emitter()).await;
        }
        if let Ok(iface_ref) = self
            .conn
            .object_server()
            .interface::<_, DbusMenuIface>(DBUSMENU_OBJECT_PATH)
            .await
        {
            let _ =
                DbusMenuIface::layout_updated(iface_ref.signal_emitter(), rev, MENU_ID_ROOT).await;
        }
    }
}

impl Drop for SniTrayHandle {
    fn drop(&mut self) {
        if let Some(t) = self.watcher_task.take() {
            t.abort();
        }
    }
}

async fn register_with_watcher(conn: &Connection, watcher_bus_name: &str) -> Result<(), String> {
    let unique_name = conn
        .unique_name()
        .map(|n| n.as_str().to_owned())
        .ok_or_else(|| "D-Bus connection has no unique name".to_owned())?;
    let proxy = Proxy::new(
        conn,
        watcher_bus_name,
        "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher",
    )
    .await
    .map_err(|err| format!("failed creating StatusNotifierWatcher proxy: {err}"))?;
    // Register with our unique bus name so KDE Plasma resolves `/StatusNotifierItem` reliably.
    let _: () = proxy
        .call("RegisterStatusNotifierItem", &(unique_name.as_str(),))
        .await
        .map_err(|err| format!("RegisterStatusNotifierItem failed: {err}"))?;
    Ok(())
}
