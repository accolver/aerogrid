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
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use futures_lite::StreamExt;
use tokio::task::JoinHandle;
use zbus::message::Type as MessageType;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, Message, MessageStream};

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
    // As on X11, keep mask changes, the synchronous unlock hook and event
    // delivery in one task. Otherwise a lock on one bus can overtake an
    // unlock stalled in the hook on the other. A disconnected or absent
    // bus must not cancel the remaining watcher.
    vec![tokio::spawn(async move {
        let session = emitter.clone();
        tokio::join!(
            async move {
                let _ = watch_session_screensaver(session_conn, session).await;
            },
            async move {
                if include_system_bus {
                    if let Ok(conn) = Connection::system().await {
                        let _ = watch_login1_system_bus(conn, emitter).await;
                    }
                }
            }
        );
    })]
}

// We already have an active unfiltered stream. Waiting for an AddMatch
// reply here can deadlock the socket reader if its bounded queue fills
// (especially on a shared Wayland connection). D-Bus processes these writes
// in order before the next method call from this connection.
async fn add_match(dbus: &zbus::fdo::DBusProxy<'_>, rule: MatchRule<'_>) -> zbus::Result<()> {
    dbus.inner().call_noreply("AddMatch", &(rule,)).await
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
            add_match(&dbus, rule).await?;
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
const LOGIN1_SESSION: &str = "org.freedesktop.login1.Session";
const LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_HINT_PATHS: usize = 64;
const MAX_PATH_BYTES: usize = 512;

enum SessionPath {
    Unknown,
    Pending {
        serial: NonZeroU32,
        deadline: tokio::time::Instant,
        hints: HashMap<String, [Option<bool>; 2]>,
    },
    Known(OwnedObjectPath),
}

impl SessionPath {
    // Send only the request. Consume its reply on the same stream as sleep
    // and owner changes so a slow login1 never blocks signal processing.
    async fn resolve(conn: &Connection, owner: Option<&str>) -> zbus::Result<Self> {
        let Some(owner) = owner else {
            return Ok(Self::Unknown);
        };
        let request = Message::method_call("/org/freedesktop/login1", "GetSessionByPID")?
            .interface("org.freedesktop.login1.Manager")?
            .destination(owner)?
            .build(&(std::process::id(),))?;
        let deadline = tokio::time::Instant::now() + LOOKUP_TIMEOUT;
        tokio::time::timeout_at(deadline, conn.send(&request))
            .await
            .map_err(|_| zbus::Error::Failure("login1 send timed out".into()))??;
        Ok(Self::Pending {
            serial: request.primary_header().serial_num(),
            deadline,
            hints: HashMap::new(),
        })
    }

    async fn next(&mut self, stream: &mut MessageStream) -> Option<zbus::Result<Message>> {
        if let Self::Pending { deadline, .. } = self {
            if tokio::time::Instant::now() < *deadline {
                if let Ok(msg) = tokio::time::timeout_at(*deadline, stream.next()).await {
                    return msg;
                }
            }
            *self = Self::Unknown;
        }
        stream.next().await
    }

    fn hint(&mut self, path: &str, msg: &Message, emitter: &LockStateEmitter) {
        // The persistent match includes other sessions. Avoid decoding their
        // property maps once our own path is known.
        match self {
            Self::Known(ours) if ours.as_str() == path => {}
            Self::Pending { hints, .. }
                if path.len() <= MAX_PATH_BYTES
                    && (hints.len() < MAX_HINT_PATHS || hints.contains_key(path)) => {}
            _ => return,
        }
        let Ok((iface, changed, _)) = msg.body().deserialize::<(
            String,
            HashMap<String, zbus::zvariant::OwnedValue>,
            Vec<String>,
        )>() else {
            return;
        };
        if iface != LOGIN1_SESSION {
            return;
        }
        let Some(active) = changed
            .get("LockedHint")
            .and_then(|v| bool::try_from(v).ok())
        else {
            return;
        };
        match self {
            Self::Known(_) => {
                emitter.set_source_locked(LockSource::Login1LockedHint, active);
            }
            Self::Pending { hints, .. } => {
                // Isolate each session's last two edges: a lock-unlock pulse
                // must restart grace even when its final value is unchanged.
                let edges = hints.entry(path.to_owned()).or_default();
                if edges[1] != Some(active) {
                    *edges = [edges[1], Some(active)];
                }
            }
            Self::Unknown => {}
        }
    }

    fn reply(&mut self, msg: &Message, emitter: &LockStateEmitter) {
        let Self::Pending {
            serial,
            deadline,
            hints,
        } = self
        else {
            return;
        };
        if msg.header().reply_serial() != Some(*serial) {
            return;
        }
        if tokio::time::Instant::now() < *deadline
            && msg.message_type() == MessageType::MethodReturn
        {
            if let Ok(path) = msg.body().deserialize::<OwnedObjectPath>() {
                if let Some(edges) = hints.remove(path.as_str()) {
                    for active in edges.into_iter().flatten() {
                        emitter.set_source_locked(LockSource::Login1LockedHint, active);
                    }
                }
                *self = Self::Known(path);
                return;
            }
        }
        *self = Self::Unknown;
    }
}

async fn subscribe_login1_rules(
    conn: &Connection,
    dbus: &zbus::fdo::DBusProxy<'_>,
    stream: &mut MessageStream,
) -> zbus::Result<Option<String>> {
    let owner_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(0, LOGIN1_BUS)?
        .build();
    add_match(dbus, owner_rule).await?;
    // The reply is an in-stream barrier: earlier owner transitions are
    // already reflected in the snapshot. Later transitions remain queued.
    let snapshot = Message::method_call("/org/freedesktop/DBus", "GetNameOwner")?
        .destination("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .build(&(LOGIN1_BUS,))?;
    conn.send(&snapshot).await?;
    let sleep = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(LOGIN1_BUS)?
        .interface("org.freedesktop.login1.Manager")?
        .member("PrepareForSleep")?
        .build();
    add_match(dbus, sleep).await?;
    // Persistent across owners. Filter by exact session path locally.
    let hints = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(LOGIN1_BUS)?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .arg(0, LOGIN1_SESSION)?
        .build();
    add_match(dbus, hints).await?;
    while let Some(msg) = stream.next().await {
        let msg = msg?;
        let hdr = msg.header();
        if hdr.reply_serial() == Some(snapshot.primary_header().serial_num())
            && hdr
                .sender()
                .is_some_and(|s| s.as_str() == "org.freedesktop.DBus")
        {
            return Ok((hdr.message_type() == MessageType::MethodReturn)
                .then(|| msg.body().deserialize::<String>().ok())
                .flatten());
        }
    }
    Ok(None)
}

async fn watch_login1_system_bus(
    conn: Connection,
    emitter: LockStateEmitter,
) -> Result<(), zbus::Error> {
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    // Retain transitions received during match installation and owner lookup.
    let mut stream = MessageStream::from(&conn);
    let mut login1_owner = tokio::time::timeout(
        LOOKUP_TIMEOUT,
        subscribe_login1_rules(&conn, &dbus, &mut stream),
    )
    .await
    .map_err(|_| zbus::Error::Failure("login1 subscription timed out".into()))??;
    let mut session = SessionPath::resolve(&conn, login1_owner.as_deref()).await?;

    while let Some(msg_res) = session.next(&mut stream).await {
        let Ok(msg) = msg_res else {
            break;
        };
        let hdr = msg.header();
        let iface = hdr.interface().map(zbus::names::InterfaceName::as_str);
        let member = hdr.member().map(zbus::names::MemberName::as_str);

        let sender = hdr.sender().map(zbus::names::UniqueName::as_str);
        if hdr.message_type() == MessageType::Signal
            && sender == Some("org.freedesktop.DBus")
            && iface == Some("org.freedesktop.DBus")
            && member == Some("NameOwnerChanged")
        {
            if let Ok((name, _old, new_owner)) =
                msg.body().deserialize::<(String, String, String)>()
            {
                let new_owner = (!new_owner.is_empty()).then_some(new_owner);
                if name == LOGIN1_BUS && login1_owner != new_owner {
                    login1_owner = new_owner;
                    // Drop the old serial, path and buffered hints, not the lock bit.
                    session = SessionPath::resolve(&conn, login1_owner.as_deref()).await?;
                }
            }
            continue;
        }

        // The bus itself can reject a request. Only the current unique
        // owner can supply a session path or a signal.
        if hdr.message_type() == MessageType::Error && sender == Some("org.freedesktop.DBus") {
            session.reply(&msg, &emitter);
            continue;
        }
        if sender.is_none() || sender != login1_owner.as_deref() {
            continue;
        }
        if hdr.message_type() != MessageType::Signal {
            if matches!(
                hdr.message_type(),
                MessageType::MethodReturn | MessageType::Error
            ) {
                session.reply(&msg, &emitter);
            }
            continue;
        }

        match (iface, member) {
            (Some("org.freedesktop.login1.Manager"), Some("PrepareForSleep")) => {
                if let Ok(sleeping) = msg.body().deserialize::<bool>() {
                    emitter.set_source_locked(LockSource::Login1Sleep, sleeping);
                }
            }
            (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged")) => {
                if let Some(path) = hdr.path() {
                    session.hint(path.as_str(), &msg, &emitter);
                }
            }
            _ => {}
        }
    }
    Ok(())
}
