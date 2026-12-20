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
const MENU_ID_WORKSPACE_BASE: i32 = 100;

/// Canonical `com.canonical.dbusmenu` layout node tuple `(id, props, children)`.
pub type DbusMenuNode = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

#[derive(Debug, Default)]
struct SharedTrayData {
    state: TrayMenuState,
    revision: u32,
    workspace_by_id: HashMap<i32, String>,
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
        "aerospace-rs"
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
        aerogrid_argb32_icon_16x16()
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

    if let Some(warn) = guard.state.wal_warning.as_deref() {
        items.push((
            MENU_ID_WAL_WARNING,
            make_menu_item_props(&format!("WAL Warning: {warn}"), false),
        ));
    }
    if let Some(warn) = guard.state.login_item_warning.as_deref() {
        items.push((
            MENU_ID_LOGIN_WARNING,
            make_menu_item_props(&format!("Autostart Warning: {warn}"), false),
        ));
    }
    if let Some(mode) = guard.state.active_mode.as_deref() {
        if mode != "main" {
            items.push((
                MENU_ID_EXIT_MODE,
                make_menu_item_props(&format!("Exit '{mode}' -> main"), true),
            ));
        }
    }
    let workspaces = guard.state.workspaces.clone();
    let active_ws = guard.state.active_workspace.clone();
    for (idx, ws) in workspaces.into_iter().enumerate() {
        let item_id = MENU_ID_WORKSPACE_BASE + i32::try_from(idx).unwrap_or(0);
        let label = if ws == active_ws {
            format!("• {ws}")
        } else {
            format!("  {ws}")
        };
        guard.workspace_by_id.insert(item_id, ws);
        items.push((item_id, make_menu_item_props(&label, true)));
    }

    let toggle_label = if guard.state.enabled {
        "Disable AeroGrid"
    } else {
        "Enable AeroGrid"
    };
    items.push((
        MENU_ID_TOGGLE_ENABLE,
        make_menu_item_props(toggle_label, true),
    ));
    items.push((MENU_ID_RELOAD, make_menu_item_props("Reload Config", true)));
    items.push((
        MENU_ID_RECOVER,
        make_menu_item_props("Recover Windows", true),
    ));
    items.push((MENU_ID_QUIT, make_menu_item_props("Quit AeroGrid", true)));
    if guard.state.read_only {
        for (id, props) in &mut items {
            if *id != MENU_ID_QUIT {
                props.insert("enabled".into(), OwnedValue::from(false));
            }
        }
    }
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
