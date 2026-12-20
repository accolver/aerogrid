//! Multi-signal Linux screen-lock & sleep watcher (`TDD.md §8.3`, `R2-C1`).
//!
//! Subscribes on the Session D-Bus to:
//! - `org.gnome.ScreenSaver` (`ActiveChanged(bool)`)
//! - `org.freedesktop.ScreenSaver` (`ActiveChanged(bool)`)
//!
//! Also subscribes best-effort on the System D-Bus to:
//! - `org.freedesktop.login1.Manager` (`PrepareForSleep(bool)`)
//! - `org.freedesktop.login1.Session` (`PropertiesChanged` -> `LockedHint`)
//!
//! Deduplicates rapid duplicate lock/unlock transitions across sources so `DaemonBrain` receives
//! clean `PlatformEvent::SessionLocked` / `PlatformEvent::SessionUnlocked` pairs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use futures_lite::StreamExt;
use tokio::task::JoinHandle;
use zbus::message::Type as MessageType;
use zbus::names::BusName;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use aero_platform::{PlatformEvent, SimInstant};

/// Independent lock/sleep source bits tracked by [`LockStateEmitter`] (`R1-H1`).
///
/// `SessionUnlocked` only emits when EVERY active lock source transitions back to `false` so
/// wake-from-sleep (`PrepareForSleep(false)`) cannot prematurely unlock Brain while the screen
/// locker (`ScreenSaver` / `LockedHint`) is still active!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LockSource {
    GnomeScreenSaver = 1 << 0,
    FreedesktopScreenSaver = 1 << 1,
    Login1LockedHint = 1 << 2,
    Login1Sleep = 1 << 3,
}

/// Shared multi-source lock-state tracker emitting `SessionLocked` / `SessionUnlocked`.
#[derive(Clone)]
pub struct LockStateEmitter {
    mask: Arc<AtomicU8>,
    event_sink: Arc<dyn Fn(PlatformEvent) + Send + Sync>,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
    on_unlock_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for LockStateEmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockStateEmitter")
            .field("mask", &self.mask.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl LockStateEmitter {
    #[must_use]
    pub fn new(
        event_sink: Arc<dyn Fn(PlatformEvent) + Send + Sync>,
        clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
        on_unlock_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self {
            mask: Arc::new(AtomicU8::new(0)),
            event_sink,
            clock_now,
            on_unlock_hook,
        }
    }

    /// Updates a specific lock/sleep source bit; emits `SessionLocked` on `0 -> non-zero` and
    /// `SessionUnlocked` ONLY on `non-zero -> 0` (`R1-H1`).
    pub fn set_source_locked(&self, source: LockSource, active: bool) {
        let bit = source as u8;
        let prev = if active {
            self.mask.fetch_or(bit, Ordering::AcqRel)
        } else {
            self.mask.fetch_and(!bit, Ordering::AcqRel)
        };
        let next = if active { prev | bit } else { prev & !bit };
        let was_locked = prev != 0;
        let is_locked = next != 0;
        if was_locked == is_locked {
            return;
        }
        let at = (self.clock_now)();
        if is_locked {
            (self.event_sink)(PlatformEvent::SessionLocked { at });
        } else {
            if let Some(hook) = &self.on_unlock_hook {
                hook();
            }
            (self.event_sink)(PlatformEvent::SessionUnlocked { at });
        }
    }

    /// Returns `true` iff any lock or sleep source is currently active.
    #[must_use]
    pub fn is_locked(&self) -> bool {
        self.mask.load(Ordering::Acquire) != 0
    }
}

// zbus's default blocking connect can outlive cancellation and prevent
// runtime teardown if an optional bus stops accepting connections.
async fn optional_bus(address: zbus::Address) -> Option<Connection> {
    let stream = tokio::net::UnixStream::connect(crate::unix_bus_path(&address)?)
        .await
        .ok()?;
    let conn = zbus::connection::Builder::unix_stream(stream)
        .build()
        .await
        .ok()?;
    if address
        .guid()
        .is_some_and(|guid| guid != conn.server_guid().inner())
    {
        return None;
    }
    Some(conn)
}

/// X11 has no required D-Bus connection. Poll both independent watches in
/// one task so a mask transition and its synchronous callback cannot be
/// overtaken by the other source. Dropping this future stops both watches.
pub async fn watch_x11_session(emitter: LockStateEmitter) {
    let session = emitter.clone();
    tokio::join!(
        async move {
            if let Ok(address) = zbus::Address::session() {
                if let Some(conn) = optional_bus(address).await {
                    let _ = watch_session_screensaver(conn, session).await;
                }
            }
        },
        async move {
            if let Ok(address) = zbus::Address::system() {
                if let Some(conn) = optional_bus(address).await {
                    let _ = watch_login1_system_bus(conn, emitter).await;
                }
            }
        }
    );
}

/// Spawns session-bus (`org.gnome.ScreenSaver` + `org.freedesktop.ScreenSaver`) and best-effort
/// system-bus (`org.freedesktop.login1`) lock/sleep watcher tasks on the current Tokio runtime.
pub fn spawn_lock_watchers(
    session_conn: Connection,
    emitter: LockStateEmitter,
    include_system_bus: bool,
) -> Vec<JoinHandle<()>> {
    let mut handles = Vec::new();

    let session_emitter = emitter.clone();
    handles.push(tokio::spawn(async move {
        let _ = watch_session_screensaver(session_conn, session_emitter).await;
    }));

    if include_system_bus {
        handles.push(tokio::spawn(async move {
            if let Ok(sys_conn) = Connection::system().await {
                let _ = watch_login1_system_bus(sys_conn, emitter).await;
            }
        }));
    }

    handles
}

/// Watches `org.gnome.ScreenSaver` and `org.freedesktop.ScreenSaver` `ActiveChanged(bool)` signals
/// on `conn` until cancelled or disconnected.
pub async fn watch_session_screensaver(
    conn: Connection,
    emitter: LockStateEmitter,
) -> Result<(), zbus::Error> {
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    // Activate the receiver before AddMatch: a signal may follow the
    // first rule immediately, while the second RPC is still in flight.
    let mut stream = MessageStream::from(&conn);
    for iface in ["org.gnome.ScreenSaver", "org.freedesktop.ScreenSaver"] {
        if let Ok(rule) = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface(iface)
            .and_then(|b| b.member("ActiveChanged"))
            .map(zbus::match_rule::Builder::build)
        {
            let _ = dbus.add_match_rule(rule).await;
        }
    }

    while let Some(msg_res) = stream.next().await {
        let Ok(msg) = msg_res else {
            break;
        };
        let hdr = msg.header();
        if hdr.message_type() != MessageType::Signal {
            continue;
        }
        let iface = hdr.interface().map(zbus::names::InterfaceName::as_str);
        let member = hdr.member().map(zbus::names::MemberName::as_str);
        if member == Some("ActiveChanged") {
            let source = match iface {
                Some("org.gnome.ScreenSaver") => Some(LockSource::GnomeScreenSaver),
                Some("org.freedesktop.ScreenSaver") => Some(LockSource::FreedesktopScreenSaver),
                _ => None,
            };
            if let Some(src) = source {
                if let Ok(active) = msg.body().deserialize::<bool>() {
                    emitter.set_source_locked(src, active);
                }
            }
        }
    }
    Ok(())
}

const LOGIN1_BUS: &str = "org.freedesktop.login1";

fn session_rule(path: &OwnedObjectPath) -> zbus::Result<MatchRule<'_>> {
    Ok(MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(LOGIN1_BUS)?
        .path(path.as_str())?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .arg(0, "org.freedesktop.login1.Session")?
        .build())
}

async fn refresh_login1_session(
    conn: &Connection,
    dbus: &zbus::fdo::DBusProxy<'_>,
    previous: Option<OwnedObjectPath>,
    owner: Option<&str>,
) -> Option<OwnedObjectPath> {
    // Retire the old path, never the lock bit. A replacement may reuse
    // this path for another session, or assign our PID a different path.
    if let Some(old) = previous {
        if let Ok(rule) = session_rule(&old) {
            let _ = dbus.remove_match_rule(rule).await;
        }
    }
    // Resolve our own session object path via `GetSessionByPID(getpid())` so other users'
    // sessions or SSH TTYs NEVER toggle our Brain lock state (`R1-H1`). Pin the
    // RPC to the owner being processed, not the next service in a restart race.
    let mgr = Proxy::new(
        conn,
        owner?,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .ok()?;
    let path: OwnedObjectPath = mgr
        .call("GetSessionByPID", &(std::process::id(),))
        .await
        .ok()?;
    dbus.add_match_rule(session_rule(&path).ok()?).await.ok()?;
    Some(path)
}

async fn subscribe_login1_rules(dbus: &zbus::fdo::DBusProxy<'_>) -> Option<String> {
    // Pin match rules strictly to `.sender("org.freedesktop.login1")` so unprivileged local users
    // on the System D-Bus CANNOT spoof `PrepareForSleep` or `LockedHint` (`R1-H1`)!
    if let Ok(rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(LOGIN1_BUS)
        .and_then(|b| b.interface("org.freedesktop.login1.Manager"))
        .and_then(|b| b.member("PrepareForSleep"))
        .map(zbus::match_rule::Builder::build)
    {
        let _ = dbus.add_match_rule(rule).await;
    }
    if let Ok(rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender("org.freedesktop.DBus")
        .and_then(|b| b.interface("org.freedesktop.DBus"))
        .and_then(|b| b.member("NameOwnerChanged"))
        .and_then(|b| b.arg(0, LOGIN1_BUS))
        .map(zbus::match_rule::Builder::build)
    {
        let _ = dbus.add_match_rule(rule).await;
    }

    dbus.get_name_owner(BusName::try_from(LOGIN1_BUS).ok()?)
        .await
        .ok()
        .map(|o| o.to_string())
}

async fn watch_login1_system_bus(
    conn: Connection,
    emitter: LockStateEmitter,
) -> Result<(), zbus::Error> {
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    // Retain transitions received during match installation and owner lookup.
    let mut stream = MessageStream::from(&conn);
    let mut login1_owner = subscribe_login1_rules(&dbus).await;
    let mut my_session_path =
        refresh_login1_session(&conn, &dbus, None, login1_owner.as_deref()).await;

    while let Some(msg_res) = stream.next().await {
        let Ok(msg) = msg_res else {
            break;
        };
        let hdr = msg.header();
        if hdr.message_type() != MessageType::Signal {
            continue;
        }
        let iface = hdr.interface().map(zbus::names::InterfaceName::as_str);
        let member = hdr.member().map(zbus::names::MemberName::as_str);

        let sender = hdr.sender().map(zbus::names::UniqueName::as_str);
        if sender == Some("org.freedesktop.DBus")
            && iface == Some("org.freedesktop.DBus")
            && member == Some("NameOwnerChanged")
        {
            if let Ok((name, _old, new_owner)) =
                msg.body().deserialize::<(String, String, String)>()
            {
                if name == LOGIN1_BUS && login1_owner.as_deref() != Some(new_owner.as_str()) {
                    login1_owner = (!new_owner.is_empty()).then_some(new_owner);
                    my_session_path = refresh_login1_session(
                        &conn,
                        &dbus,
                        my_session_path,
                        login1_owner.as_deref(),
                    )
                    .await;
                }
            }
            continue;
        }

        // Reject any System D-Bus signal not emitted by `org.freedesktop.login1`'s live owner!
        if sender.is_none() || sender != login1_owner.as_deref() {
            continue;
        }

        match (iface, member) {
            (Some("org.freedesktop.login1.Manager"), Some("PrepareForSleep")) => {
                if let Ok(sleeping) = msg.body().deserialize::<bool>() {
                    emitter.set_source_locked(LockSource::Login1Sleep, sleeping);
                }
            }
            (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged")) => {
                let path_ok = my_session_path.as_ref().is_some_and(|sp| {
                    hdr.path().map(zbus::zvariant::ObjectPath::as_str) == Some(sp.as_str())
                });
                if !path_ok {
                    continue;
                }
                if let Ok((prop_iface, changed, _invalidated)) = msg.body().deserialize::<(
                    String,
                    HashMap<String, zbus::zvariant::OwnedValue>,
                    Vec<String>,
                )>() {
                    if prop_iface == "org.freedesktop.login1.Session" {
                        if let Some(val) = changed.get("LockedHint") {
                            if let Ok(locked_hint) = bool::try_from(val) {
                                emitter
                                    .set_source_locked(LockSource::Login1LockedHint, locked_hint);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}
