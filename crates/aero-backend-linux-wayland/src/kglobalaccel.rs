//! Pure-`zbus` KDE Plasma 6 `org.kde.kglobalaccel` hotkey registrar & 3-step cleanup client
//! (`TDD.md §8.3`, `AGENTS.md §4`, `R1-C2`, `R1-H6`, `R2-H5`).
//!
//! Hard invariants enforced here:
//! - ALWAYS passes D-Bus signature `a(ai)` (`Vec<(Vec<i32>,)>`, 4-int padded `[combo, 0, 0, 0]`)
//!   with flag `0x6` (`SetPresent (0x2) | NoAutoloading (0x4)`) to prevent KDE Bug #524700
//!   `kwin_wayland` `SIGABRT` (`R1-C1`).
//! - ALWAYS runs serialized 3-step cleanup (`getComponent` -> `shortcutNames` -> serialized
//!   1-at-a-time `unregister` -> `Component.cleanUp()`) so `SIGKILL`-orphaned `isPresent == true`
//!   actions are reliably removed.
//! - Subscribes to `globalShortcutPressed(s, s, i64)` (signed `i64` timestamp!) strictly filtered
//!   by `kglobalaccel_bus_name`'s live unique owner so other session-bus clients cannot spoof
//!   hotkeys (`R1-H2`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures_lite::StreamExt;
use tokio::task::JoinHandle;
use zbus::message::Type as MessageType;
use zbus::names::BusName;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use aero_platform::{CompiledBinding, PlatformEvent, SimInstant};

use crate::kde::service::StreamGuard;
use crate::keymap::{KGLOBALACCEL_FLAGS_SET_PRESENT_NO_AUTOLOADING, encode_kde_binding};

/// Wire type for `org.kde.KGlobalAccel.setShortcutKeys` (`D-Bus signature "a(ai)"`, `R1-C1`).
pub type KGlobalAccelKeySeqList = Vec<(Vec<i32>,)>;

/// Well-known `KGlobalAccel` component identifier owned by `AeroGrid`.
pub const KGLOBALACCEL_COMPONENT: &str = "aerospace-rs";
/// Friendly component name displayed in KDE System Settings -> Shortcuts.
pub const KGLOBALACCEL_FRIENDLY_COMPONENT: &str = "AeroGrid";
/// Default D-Bus service name for `kglobalacceld` (parameterized in tests).
pub const KGLOBALACCEL_BUS_NAME: &str = "org.kde.kglobalaccel";
/// Object path for the root `org.kde.KGlobalAccel` interface.
pub const KGLOBALACCEL_PATH: &str = "/kglobalaccel";

/// Outcome summary of applying a mode's bindings via `KGlobalAccel`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KGlobalAccelApplyReport {
    pub registered: usize,
    pub warnings: Vec<String>,
    /// Active `action_unique_name -> binding_id` map for `globalShortcutPressed` dispatch.
    pub action_to_binding: BTreeMap<String, u32>,
}

/// Runs the mandatory 3-step serialized cleanup against `org.kde.kglobalaccel` (`R1-C2`):
/// 1. `getComponent("aerospace-rs") -> ObjectPath`
/// 2. `Component.shortcutNames() -> Vec<String>`
/// 3. Serialized 1-at-a-time `unregister("aerospace-rs", name)` followed by `Component.cleanUp()`.
pub async fn cleanup_aerospace_shortcuts(
    conn: &Connection,
    service_name: &str,
) -> Result<usize, String> {
    let root = Proxy::new(
        conn,
        service_name,
        KGLOBALACCEL_PATH,
        "org.kde.KGlobalAccel",
    )
    .await
    .map_err(|err| format!("failed to create KGlobalAccel proxy: {err}"))?;

    let comp_path: OwnedObjectPath =
        match root.call("getComponent", &(KGLOBALACCEL_COMPONENT,)).await {
            Ok(path) => path,
            Err(_) => return Ok(0),
        };

    let comp = Proxy::new(
        conn,
        service_name,
        comp_path.as_str(),
        "org.kde.kglobalaccel.Component",
    )
    .await
    .map_err(|err| format!("failed to create KGlobalAccel Component proxy: {err}"))?;

    let names: Vec<String> = comp.call("shortcutNames", &()).await.unwrap_or_default();

    let mut removed = 0usize;
    for name in names {
        let ok: bool = root
            .call("unregister", &(KGLOBALACCEL_COMPONENT, name.as_str()))
            .await
            .unwrap_or(false);
        if ok {
            removed += 1;
        }
    }
    let _: bool = comp.call("cleanUp", &()).await.unwrap_or(false);
    Ok(removed)
}

/// Replaces all active `aerospace-rs` shortcuts in `KGlobalAccel` with `bindings`.
///
/// Cleans up prior actions first, then calls `doRegister` + `setShortcutKeys` (`0x6`, 4-int padded
/// `[combo, 0, 0, 0]`) for each binding and inspects returned `Vec<Vec<i32>>` (`a(ai)`) for
/// conflicts (`R1-H6`, `AGENTS.md §4`).
pub async fn register_mode_shortcuts(
    conn: &Connection,
    service_name: &str,
    mode: &str,
    bindings: &[CompiledBinding],
    use_physical_preset: bool,
    allow_bare_single_key: bool,
) -> Result<KGlobalAccelApplyReport, String> {
    // KWin may still be draining a previous daemon's disconnect cleanup.
    // Unique names cannot be reassigned within a bus lifetime. KDE skips
    // persistence for _k_session: actions; the GUID also scopes prior buses.
    let owner = conn
        .unique_name()
        .ok_or("KGlobalAccel registration requires a session bus unique name")?;
    let _ = cleanup_aerospace_shortcuts(conn, service_name).await;

    let mut report = KGlobalAccelApplyReport::default();
    if bindings.is_empty() {
        return Ok(report);
    }

    let root = Proxy::new(
        conn,
        service_name,
        KGLOBALACCEL_PATH,
        "org.kde.KGlobalAccel",
    )
    .await
    .map_err(|err| format!("failed to create KGlobalAccel proxy: {err}"))?;

    for b in bindings {
        let encoded = match encode_kde_binding(b, use_physical_preset, allow_bare_single_key) {
            Ok(enc) => enc,
            Err(warn) => {
                report.warnings.push(warn);
                continue;
            }
        };
        let unique_name = format!(
            "_k_session:{}{owner}:mode-{mode}-id-{}",
            conn.server_guid(),
            b.id
        );
        let friendly_action = format!("AeroGrid [{mode}] {}", b.raw_notation);
        let action_id: Vec<&str> = vec![
            KGLOBALACCEL_COMPONENT,
            unique_name.as_str(),
            KGLOBALACCEL_FRIENDLY_COMPONENT,
            friendly_action.as_str(),
        ];

        if let Err(err) = root
            .call::<_, _, ()>("doRegister", &(action_id.clone(),))
            .await
        {
            report.warnings.push(format!(
                "KGlobalAccel doRegister failed for '{}': {err}",
                b.raw_notation
            ));
            continue;
        }

        // Mandatory D-Bus signature `a(ai)`: 4-int sequence `[(combo, 0, 0, 0)]` + flag `0x6`
        // (`SetPresent | NoAutoloading`, prevents KDE Bug #524700 `SIGABRT`, `R1-C1`)!
        let keys: KGlobalAccelKeySeqList = vec![(encoded.qt_sequence_4.to_vec(),)];
        match root
            .call::<_, _, KGlobalAccelKeySeqList>(
                "setShortcutKeys",
                &(
                    action_id,
                    keys,
                    KGLOBALACCEL_FLAGS_SET_PRESENT_NO_AUTOLOADING,
                ),
            )
            .await
        {
            Ok(applied) => {
                let matched = applied.iter().any(|(seq,)| {
                    seq.len() == 4
                        && seq[0] == encoded.qt_combo
                        && seq[1] == 0
                        && seq[2] == 0
                        && seq[3] == 0
                });
                if matched {
                    report.action_to_binding.insert(unique_name, b.id);
                    report.registered += 1;
                } else {
                    // Clean up conflicted/empty action so dead entries never linger (`R1-L4`).
                    let _: Result<bool, _> = root
                        .call(
                            "unregister",
                            &(KGLOBALACCEL_COMPONENT, unique_name.as_str()),
                        )
                        .await;
                    report.warnings.push(format!(
                        "KDE shortcut '{}' conflicted or was altered by KGlobalAccel (applied: {:?})",
                        b.raw_notation, applied
                    ));
                }
            }
            Err(err) => {
                let _: Result<bool, _> = root
                    .call(
                        "unregister",
                        &(KGLOBALACCEL_COMPONENT, unique_name.as_str()),
                    )
                    .await;
                report.warnings.push(format!(
                    "KGlobalAccel setShortcutKeys failed for '{}': {err}",
                    b.raw_notation
                ));
            }
        }
    }

    Ok(report)
}

/// Subscribes to `org.kde.kglobalaccel.Component.globalShortcutPressed(s, s, i64)` (strictly
/// signed `i64`!) restricted to signals sent by `service_name`'s live unique bus owner so
/// arbitrary session-bus clients cannot spoof global hotkeys (`R1-H2`).
pub fn spawn_kglobalaccel_listener(
    conn: Connection,
    service_name: String,
    action_map: Arc<Mutex<BTreeMap<String, u32>>>,
    event_sink: Arc<dyn Fn(PlatformEvent) + Send + Sync>,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
) -> JoinHandle<()> {
    spawn_listener(conn, service_name, action_map, event_sink, clock_now, None)
}

pub(crate) fn spawn_listener(
    conn: Connection,
    service_name: String,
    action_map: Arc<Mutex<BTreeMap<String, u32>>>,
    event_sink: Arc<dyn Fn(PlatformEvent) + Send + Sync>,
    clock_now: Arc<dyn Fn() -> SimInstant + Send + Sync>,
    observation: Option<StreamGuard>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(dbus) = zbus::fdo::DBusProxy::new(&conn).await else {
            return;
        };
        if let Ok(bus_name) = BusName::try_from(service_name.as_str()) {
            if let Ok(rule) = MatchRule::builder()
                .msg_type(MessageType::Signal)
                .sender(bus_name)
                .and_then(|b| b.interface("org.kde.kglobalaccel.Component"))
                .and_then(|b| b.member("globalShortcutPressed"))
                .map(zbus::match_rule::Builder::build)
            {
                let _ = dbus.add_match_rule(rule).await;
            }
        }
        if let Ok(rule) = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.interface("org.freedesktop.DBus"))
            .and_then(|b| b.member("NameOwnerChanged"))
            .and_then(|b| b.arg(0, service_name.as_str()))
            .map(zbus::match_rule::Builder::build)
        {
            let _ = dbus.add_match_rule(rule).await;
        }

        let mut expected_owner: Option<String> = match BusName::try_from(service_name.as_str()).ok()
        {
            Some(bn) => dbus
                .get_name_owner(bn.to_owned())
                .await
                .ok()
                .map(|o| o.to_string()),
            None => None,
        };

        let mut stream = MessageStream::from(&conn);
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

            if iface == Some("org.freedesktop.DBus") && member == Some("NameOwnerChanged") {
                if let Ok((name, _old, new_owner)) =
                    msg.body().deserialize::<(String, String, String)>()
                {
                    if name == service_name {
                        expected_owner = (!new_owner.is_empty()).then_some(new_owner);
                    }
                }
                continue;
            }

            if iface != Some("org.kde.kglobalaccel.Component")
                || member != Some("globalShortcutPressed")
            {
                continue;
            }
            // Enforce live bus-owner authentication (`R1-H2`)!
            let sender = hdr.sender().map(zbus::names::UniqueName::as_str);
            if expected_owner.is_none() {
                if let Ok(bn) = BusName::try_from(service_name.as_str()) {
                    expected_owner = dbus.get_name_owner(bn).await.ok().map(|o| o.to_string());
                }
            }
            if sender.is_none() || sender != expected_owner.as_deref() {
                continue;
            }

            // Strictly signed `i64` timestamp (`R1-H6`)!
            let Ok((component, action_unique, _timestamp)) =
                msg.body().deserialize::<(String, String, i64)>()
            else {
                continue;
            };
            if component != KGLOBALACCEL_COMPONENT {
                continue;
            }
            // Freeze must see an unfinished press throughout resolution,
            // timestamp capture, ingress publication and sink delivery.
            let guard = observation.as_ref().and_then(|stream| stream.0.begin());
            let binding_id = action_map
                .lock()
                .ok()
                .and_then(|g| g.get(&action_unique).copied());
            if let Some(id) = binding_id {
                let at = (clock_now)();
                if let (Some(stream), Some(_)) = (&observation, &guard) {
                    stream.0.ingress(id, at);
                }
                (event_sink)(PlatformEvent::HotkeyTriggered { binding_id: id, at });
            }
        }
    })
}
