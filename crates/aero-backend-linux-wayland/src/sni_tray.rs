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
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_lite::StreamExt;
use tokio::task::JoinHandle;
use zbus::fdo::{self, DBusProxy};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{
    Connection, ObjectPath, OwnedVariant as OwnedValue, Proxy, Variant as Value, interface,
};

use aero_platform::backend::TrayApp;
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
const MENU_ID_EMPTY: i32 = 9;
const MENU_ID_SEP_MODE: i32 = 10;
const MENU_ID_SEP_WARNINGS: i32 = 11;
const MENU_ID_SEP_WORKSPACES: i32 = 12;
const MENU_ID_SEP_QUIT: i32 = 13;
const MENU_ID_EDIT_CONFIG: i32 = 14;
const MENU_ID_OPEN_EDITOR: i32 = 15;
const MENU_ID_WORKSPACE_BASE: i32 = 100;
// Switch and apps submenu. Application rows have their own non-recycled IDs.
const WORKSPACE_ID_STRIDE: i32 = 2;

/// Canonical `com.canonical.dbusmenu` layout node tuple `(id, props, children)`.
pub type DbusMenuNode = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

#[derive(Debug, Default)]
struct SharedTrayData {
    state: TrayMenuState,
    revision: u32,
    workspace_ids: HashMap<String, i32>,
    app_ids: HashMap<(i32, u64, usize), i32>,
    next_id: i32,
}

impl SharedTrayData {
    fn allocate(&mut self, count: i32) -> Option<i32> {
        let first = self.next_id;
        self.next_id = first.checked_add(count)?;
        Some(first)
    }

    // A delayed click must never select a different workspace after a reorder or removal.
    fn update_workspaces(&mut self, state: &TrayMenuState) {
        let mut previous = std::mem::take(&mut self.workspace_ids);
        let mut previous_apps = std::mem::take(&mut self.app_ids);
        for name in &state.workspaces {
            let Some(id) = previous
                .remove(name)
                .or_else(|| self.allocate(WORKSPACE_ID_STRIDE))
            else {
                continue;
            };
            self.workspace_ids.insert(name.clone(), id);
            if let Some(apps) = state.mac.by_workspace.get(name) {
                for (index, app) in apps.iter().enumerate() {
                    let key = app_key(id, app, index);
                    if let Some(row) = previous_apps.remove(&key).or_else(|| self.allocate(1)) {
                        self.app_ids.insert(key, row);
                    }
                }
            }
        }
    }
}

// Only disabled rows can use positional identity. Never retarget an old click.
fn app_key(workspace: i32, app: &TrayApp, index: usize) -> (i32, u64, usize) {
    (workspace, app.token, if app.token == 0 { index } else { 0 })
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
    let (bg, border, fg): ([u8; 4], [u8; 4], [u8; 4]) = if !enabled {
        (
            [0xE0, 0x44, 0x40, 0x3C], // muted warm gray when disabled (#44403C)
            [0xFF, 0x57, 0x53, 0x4E], // muted warm border (#57534E)
            [0xFF, 0xDB, 0xD5, 0xD1], // soft stone text (#DBD5D1)
        )
    } else if mode_active {
        (
            [0xFF, 0xEA, 0x58, 0x0C], // Rust Ember fill when in non-main mode (#EA580C)
            [0xFF, 0xFD, 0xBA, 0x74], // light ember border (#FDBA74)
            [0xFF, 0xFF, 0xFF, 0xFF], // crisp white text (#FFFFFF)
        )
    } else {
        (
            [0xFF, 0x1F, 0x1B, 0x18], // warm carbon pill matching Rust Ember icon (#1F1B18)
            [0xFF, 0xFB, 0x92, 0x3C], // Rust Ember accent border (#FB923C)
            [0xFF, 0xF8, 0xFA, 0xFC], // crisp off-white text (#F8FAFC)
        )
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

/// Big-endian ARGB32 16x16 `AeroGrid` Rust Ember Bento Master icon (`(width, height, bytes)`).
#[must_use]
pub fn aerogrid_argb32_icon_16x16() -> Vec<(i32, i32, Vec<u8>)> {
    const W: usize = 16;
    const H: usize = 16;
    let mut buf = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let dx = x.min(W - 1 - x);
            let dy = y.min(H - 1 - y);
            // Clip 3 corner pixels per corner for a smooth 16x16 squircle silhouette.
            if dx + dy < 2 {
                continue;
            }
            let px: [u8; 4] = if (2..=7).contains(&x) && (2..=13).contains(&y) {
                if y == 3 && (3..=5).contains(&x) {
                    // Crisp white header bar inside master tile blended over #FB923C.
                    [0xFF, 0xFD, 0xDF, 0xC8]
                } else {
                    // Rust Ember vertical gradient (#FB923C -> #EA580C).
                    let t = u16::try_from(y - 2).unwrap_or(0);
                    let r = u8::try_from(0xFB - (t * (0xFB - 0xEA)) / 11).unwrap_or(0xEA);
                    let g = u8::try_from(0x92 - (t * (0x92 - 0x58)) / 11).unwrap_or(0x58);
                    let b = u8::try_from(0x3C - (t * (0x3C - 0x0C)) / 11).unwrap_or(0x0C);
                    [0xFF, r, g, b]
                }
            } else if (9..=13).contains(&x) && (2..=7).contains(&y) {
                [0xFF, 0x32, 0x2C, 0x28] // top-right warm graphite pane (#322C28)
            } else if (9..=13).contains(&x) && (9..=13).contains(&y) {
                [0xFF, 0x23, 0x1F, 0x1C] // bottom-right deep carbon pane (#231F1C)
            } else {
                // Warm carbon squircle background (#1F1B18 -> #0D0B0A).
                let t = u16::try_from(x + y).unwrap_or(0);
                let r = u8::try_from(0x1F - (t * (0x1F - 0x0D)) / 30).unwrap_or(0x0D);
                let g = u8::try_from(0x1B - (t * (0x1B - 0x0B)) / 30).unwrap_or(0x0B);
                let b = u8::try_from(0x18 - (t * (0x18 - 0x0A)) / 30).unwrap_or(0x0A);
                [0xFF, r, g, b]
            };
            let idx = (y * W + x) * 4;
            buf[idx..idx + 4].copy_from_slice(&px);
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
        let ws = guard.state.workspace_label(ws);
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
        OwnedValue::from(i32::from(checked)),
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

type MenuEntry = (i32, HashMap<String, OwnedValue>);

#[derive(Default)]
struct Menu {
    root: Vec<MenuEntry>,
    submenus: HashMap<i32, Vec<MenuEntry>>,
}

impl Menu {
    fn add_submenu(&mut self, id: i32, label: &str, enabled: bool, children: Vec<MenuEntry>) {
        let mut props = make_menu_item_props(label, enabled);
        props.insert("children-display".into(), owned_str("submenu"));
        self.root.push((id, props));
        self.submenus.insert(id, children);
    }

    fn entries(self) -> impl Iterator<Item = MenuEntry> {
        self.root
            .into_iter()
            .chain(self.submenus.into_values().flatten())
    }

    fn layout(&mut self, entry: MenuEntry, depth: i32, names: &[String]) -> DbusMenuNode {
        let (id, props) = entry;
        let children = if depth == 0 {
            Vec::new()
        } else if id == MENU_ID_ROOT {
            std::mem::take(&mut self.root)
        } else {
            self.submenus.remove(&id).unwrap_or_default()
        };
        let nodes = children
            .into_iter()
            .filter_map(|child| {
                Value::from(self.layout(child, depth.saturating_sub(1), names))
                    .try_to_owned()
                    .ok()
            })
            .collect();
        (id, filter_props(props, names), nodes)
    }
}

fn app_label(app: &TrayApp) -> String {
    let name = [app.name.as_str(), app.id.as_str()]
        .into_iter()
        .find(|s| !s.trim().is_empty() && !s.contains(['/', '\\']) && !s.contains(char::is_control))
        .unwrap_or("Application");
    let name = name.chars().take(32).collect::<String>().replace('_', "__");
    format!("{name} ×{}", app.count)
}

fn app_icon(app: &TrayApp) -> &str {
    // Pass a theme key only. Never ask the panel to resolve an arbitrary path.
    [app.id.as_str(), app.name.as_str()]
        .into_iter()
        .find(|s| {
            s.len() <= 128
                && s.starts_with(|c: char| c.is_ascii_alphanumeric())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
        .unwrap_or("application-x-executable")
}

fn add_workspaces(menu: &mut Menu, guard: &SharedTrayData, active: &str, interactive: bool) {
    let mut empty = Vec::new();
    for ws in &guard.state.workspaces {
        let Some(&id) = guard.workspace_ids.get(ws) else {
            continue;
        };
        let label = guard.state.workspace_label(ws).replace('_', "__");
        let apps = guard
            .state
            .mac
            .by_workspace
            .get(ws)
            .map_or(&[][..], Vec::as_slice);
        let Some(first) = apps.first() else {
            empty.push((
                id,
                make_checkable_item_props(&label, interactive, ws == active),
            ));
            continue;
        };
        let mut summary = apps
            .iter()
            .take(2)
            .map(app_label)
            .collect::<Vec<_>>()
            .join(", ");
        if apps.len() > 2 {
            let _ = write!(summary, " +{}", apps.len() - 2);
        }
        let mut row =
            make_checkable_item_props(&format!("{label}    {summary}"), interactive, ws == active);
        row.insert("icon-name".into(), owned_str(app_icon(first)));
        menu.root.push((id, row));

        // Plasma supports just one icon per item. Keep the workspace itself one click away.
        let mut rows = Vec::new();
        for (index, app) in apps.iter().enumerate() {
            let Some(&row_id) = guard.app_ids.get(&app_key(id, app, index)) else {
                continue;
            };
            let mut text = app_label(app);
            if app.floating {
                text.push_str(" · Always float");
            }
            if let Some(target) = &app.workspace {
                let _ = write!(
                    text,
                    " · Open on {}",
                    guard.state.workspace_label(target).replace('_', "__")
                );
            }
            let mut props = make_menu_item_props(&text, interactive && app.token != 0);
            props.insert("icon-name".into(), owned_str(app_icon(app)));
            rows.push((row_id, props));
        }
        menu.add_submenu(id + 1, &format!("Applications on {label}"), true, rows);
    }
    if !empty.is_empty() {
        menu.add_submenu(MENU_ID_EMPTY, "Empty Workspaces", interactive, empty);
    }
}

fn build_menu_entries(guard: &SharedTrayData) -> Menu {
    let mut menu = Menu::default();
    let items = &mut menu.root;
    let interactive = guard.state.enabled && !guard.state.read_only;

    // 1. Prominent top escape hatch when in a non-main binding mode (mirrors macOS tray).
    if guard.state.enabled
        && let Some(mode) = guard.state.active_mode.as_deref()
        && mode != "main"
    {
        items.push((
            MENU_ID_EXIT_MODE,
            make_menu_item_props(
                &format!("Exit '{mode}' mode -> main"),
                !guard.state.read_only,
            ),
        ));
        items.push((MENU_ID_SEP_MODE, make_separator_props()));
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
        make_menu_item_props(
            &format!(
                "Workspace: {}",
                guard.state.workspace_label(&active_ws).replace('_', "__")
            ),
            false,
        ),
    ));
    add_workspaces(&mut menu, guard, &active_ws, interactive);
    let items = &mut menu.root;
    items.push((MENU_ID_SEP_WORKSPACES, make_separator_props()));

    // 4. Operational controls (mirrors macOS tray).
    items.push((
        MENU_ID_TOGGLE_ENABLE,
        make_checkable_item_props("Enabled", !guard.state.read_only, guard.state.enabled),
    ));
    if !guard.state.read_only {
        items.push((MENU_ID_EDIT_CONFIG, make_menu_item_props("Settings…", true)));
        items.push((
            MENU_ID_OPEN_EDITOR,
            make_menu_item_props("Open in Editor", interactive),
        ));
    }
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
    menu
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
        let guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut menu = build_menu_entries(&guard);
        let revision = guard.revision;
        drop(guard);
        let props = if parent_id == MENU_ID_ROOT {
            HashMap::from([("children-display".into(), owned_str("submenu"))])
        } else {
            menu.root
                .iter_mut()
                .chain(menu.submenus.values_mut().flatten())
                .find(|(id, _)| *id == parent_id)
                .map(|(_, props)| std::mem::take(props))
                .unwrap_or_default()
        };
        (
            revision,
            menu.layout((parent_id, props), recursion_depth, &property_names),
        )
    }

    #[allow(clippy::needless_pass_by_value)]
    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        build_menu_entries(&guard)
            .entries()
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
        let guard = self
            .shared
            .lock()
            .map_err(|_| fdo::Error::Failed("tray unavailable".into()))?;
        if id != MENU_ID_QUIT && guard.state.read_only {
            return Err(fdo::Error::AccessDenied("read-only session".into()));
        }
        let action = match id {
            MENU_ID_TOGGLE_ENABLE => Some(TrayAction::ToggleEnable),
            MENU_ID_RECOVER => Some(TrayAction::RecoverWindows),
            MENU_ID_QUIT => Some(TrayAction::Quit),
            MENU_ID_EDIT_CONFIG => Some(TrayAction::EditConfig),
            _ if !guard.state.enabled => None,
            MENU_ID_OPEN_EDITOR => Some(TrayAction::OpenInEditor),
            MENU_ID_EXIT_MODE
                if guard
                    .state
                    .active_mode
                    .as_deref()
                    .is_some_and(|m| m != "main") =>
            {
                Some(TrayAction::ExitModeToMain)
            }
            MENU_ID_RELOAD => Some(TrayAction::ReloadConfig),
            other => guard
                .workspace_ids
                .iter()
                .find(|(_, id)| **id == other)
                .map(|(ws, _)| TrayAction::SwitchWorkspace(ws.clone()))
                .or_else(|| {
                    guard.app_ids.iter().find_map(|(&(_, token, _), &row)| {
                        (row == other && token != 0).then_some(TrayAction::AppSettings(token))
                    })
                }),
        };
        drop(guard);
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
            workspace_ids: HashMap::new(),
            app_ids: HashMap::new(),
            next_id: MENU_ID_WORKSPACE_BASE,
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
            guard.update_workspaces(&next);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aerogrid_argb32_icon_16x16_renders_rust_ember_bento_master_with_line() {
        let icons = aerogrid_argb32_icon_16x16();
        assert_eq!(icons.len(), 1);
        let (w, h, ref bytes) = icons[0];
        assert_eq!((w, h), (16, 16));
        assert_eq!(bytes.len(), 16 * 16 * 4);

        let px = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * 16 + x) * 4;
            [bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]
        };
        // Transparent rounded corner.
        assert_eq!(px(0, 0), [0, 0, 0, 0]);
        // White header bar inside left master pane.
        assert_eq!(px(4, 3), [0xFF, 0xFD, 0xDF, 0xC8]);
        // Warm Rust Ember orange inside left master pane.
        let master = px(4, 8);
        assert_eq!(master[0], 0xFF);
        assert!(master[1] > 230 && master[2] > 90 && master[3] < 60);
        // Stacked warm graphite panes on the right.
        assert_eq!(px(11, 5), [0xFF, 0x32, 0x2C, 0x28]);
        assert_eq!(px(11, 11), [0xFF, 0x23, 0x1F, 0x1C]);
    }

    #[test]
    fn workspace_badge_argb32_uses_distinct_rust_ember_state_palettes() {
        let normal = render_workspace_badge_argb32("1", false, true);
        let mode = render_workspace_badge_argb32("1", true, true);
        let disabled = render_workspace_badge_argb32("1", true, false);
        assert_eq!(normal[0].2.len(), 24 * 24 * 4);
        assert_ne!(normal, mode);
        assert_ne!(normal, disabled);
        assert_ne!(mode, disabled);

        let px = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
            let i = (y * 24 + x) * 4;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        // Normal: warm carbon interior + Rust Ember #FB923C border.
        assert_eq!(px(&normal[0].2, 3, 3), [0xFF, 0x1F, 0x1B, 0x18]);
        assert_eq!(px(&normal[0].2, 12, 1), [0xFF, 0xFB, 0x92, 0x3C]);
        // Non-main mode: Rust Ember #EA580C interior + #FDBA74 border.
        assert_eq!(px(&mode[0].2, 3, 3), [0xFF, 0xEA, 0x58, 0x0C]);
        assert_eq!(px(&mode[0].2, 12, 1), [0xFF, 0xFD, 0xBA, 0x74]);
        // Disabled overrides mode_active: muted warm gray #44403C interior + #57534E border.
        assert_eq!(px(&disabled[0].2, 3, 3), [0xE0, 0x44, 0x40, 0x3C]);
        assert_eq!(px(&disabled[0].2, 12, 1), [0xFF, 0x57, 0x53, 0x4E]);
    }
}
