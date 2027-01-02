//! Wire protocol types for GNOME Shell UDS NDJSON and KDE Plasma 6 `org.aerogrid.KWinBridge`
//! D-Bus JSON envelopes (`TDD.md §8.3`, `R1-C1`, `R1-C3`).

use serde::{Deserialize, Serialize};

use aero_platform::{CoordSpace, MonitorInfo, Point, Rect, TrayAction, TrayMenuState};

/// Maximum wire frame size accepted on both GNOME UDS NDJSON and KDE D-Bus JSON RPCs (`1 MiB`).
pub const MAX_BRIDGE_FRAME_BYTES: usize = 1024 * 1024;
/// Maximum number of events accepted in a single KDE `PushEventBatch` RPC (`TDD.md §8.3`).
pub const MAX_KWIN_BATCH_EVENTS: usize = 4096;

/// Monitor metadata reported by either GNOME or KDE compositor bridges (always logical coords).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaylandMonitorWire {
    pub id: String,
    pub name: String,
    pub is_primary: bool,
    pub rect: Rect,
    pub work_area: Rect,
    pub scale_factor: f64,
}

impl WaylandMonitorWire {
    #[must_use]
    pub fn to_monitor_info(&self) -> MonitorInfo {
        let scale = if self.scale_factor.is_finite() && self.scale_factor > 0.0 {
            self.scale_factor
        } else {
            1.0
        };
        MonitorInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            is_primary: self.is_primary,
            rect: self.rect,
            work_area: self.work_area,
            coord_space: CoordSpace::Logical,
            scale_factor: scale,
            appkit_screen_index: None,
            tiling_height_inset: 0,
        }
    }
}

/// Sanitized GNOME window snapshot matching `bridges/gnome-shell/compat.js`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct GnomeWindowWire {
    pub window_id: u64,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub wm_class: String,
    #[serde(default)]
    pub wm_class_instance: String,
    #[serde(default)]
    pub gtk_application_id: Option<String>,
    #[serde(default)]
    pub sandboxed_app_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub window_type: String,
    #[serde(default)]
    pub is_transient: bool,
    #[serde(default)]
    pub is_attached_dialog: bool,
    #[serde(default)]
    pub is_skip_taskbar: bool,
    #[serde(default)]
    pub is_override_redirect: bool,
    #[serde(default = "default_true")]
    pub allows_move: bool,
    #[serde(default = "default_true")]
    pub allows_resize: bool,
    #[serde(default)]
    pub is_fullscreen: bool,
    #[serde(default)]
    pub is_minimized: bool,
    #[serde(default)]
    pub hidden_by_aerogrid: Option<bool>,
    #[serde(default)]
    pub is_xwayland: bool,
    #[serde(default)]
    pub wm_role: Option<String>,
    #[serde(default)]
    pub is_above: bool,
    #[serde(default)]
    pub min_width: Option<u32>,
    #[serde(default)]
    pub min_height: Option<u32>,
    #[serde(default)]
    pub max_width: Option<u32>,
    #[serde(default)]
    pub max_height: Option<u32>,
    #[serde(default)]
    pub frame: Rect,
}

const fn default_true() -> bool {
    true
}

/// Messages sent from `bridges/gnome-shell/extension.js` to `aerogrid-daemon`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum GnomeBridgeToDaemon {
    Hello {
        protocol_version: u32,
        #[serde(default)]
        gnome_shell_version: String,
        #[serde(default)]
        monitors: Vec<WaylandMonitorWire>,
        #[serde(default)]
        windows: Vec<GnomeWindowWire>,
        /// `true` on initial connect / lock-unlock reconnect (replays bindings & tray); `false`
        /// when answering `RequestFullRefresh` so active modal grabs are not disrupted (`R1-M7`).
        #[serde(default = "default_true")]
        is_reconnect: bool,
    },
    MonitorsChanged {
        monitors: Vec<WaylandMonitorWire>,
    },
    WindowCreated {
        window: GnomeWindowWire,
    },
    WindowDestroyed {
        window_id: u64,
    },
    WindowFocused {
        window_id: Option<u64>,
        #[serde(default)]
        explicit_user_click: bool,
    },
    WindowGeometryObserved {
        window_id: u64,
        rect: Rect,
        #[serde(default)]
        left_mouse_down: bool,
    },
    WindowTitleChanged {
        window_id: u64,
        title: String,
    },
    WindowStateChanged {
        window_id: u64,
        #[serde(default)]
        is_native_fullscreen: Option<bool>,
        #[serde(default)]
        is_minimized: Option<bool>,
    },
    ExternalActivateWindowRequested {
        window_id: u64,
    },
    PointerMoved {
        point: Point,
        #[serde(default)]
        hit_kind: String,
        #[serde(default)]
        hit_window_id: Option<u64>,
    },
    UserDragStarted {
        window_id: u64,
        gesture_id: Option<u64>,
        #[serde(default)]
        alt_move_start: Option<Rect>,
    },
    UserDragEnded {
        window_id: u64,
        gesture_id: Option<u64>,
        final_rect: Rect,
        #[serde(default)]
        pointer: Option<Point>,
    },
    HotkeyTriggered {
        binding_id: u32,
    },
    TrayAction {
        action: String,
        #[serde(default)]
        workspace: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<u64>,
    },
    FrameApplied {
        window_id: u64,
        tx_gen: u64,
        observed_rect: Rect,
    },
    WindowHidden {
        window_id: u64,
        tx_gen: u64,
    },
    WindowGone {
        window_id: u64,
        tx_gen: u64,
    },
    FocusApplied {
        focus_gen: u64,
        window_id: Option<u64>,
    },
    BindingsResult {
        token: u64,
        mode: String,
        ok: bool,
        #[serde(default)]
        warnings: Vec<String>,
    },
    CloseResult {
        token: u64,
        closed: bool,
        #[serde(default)]
        error: Option<String>,
    },
    TitlesResult {
        token: u64,
        entries: Vec<GnomeTitleEntryWire>,
    },
    DebugInfoResult {
        token: u64,
        info: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    PointerPosition {
        token: u64,
        point: Point,
    },
    NativeWindowStateResult {
        token: u64,
        changed: bool,
        active: bool,
        #[serde(default)]
        error: Option<String>,
    },
    RestoreSummary {
        token: u64,
        restored: usize,
        failed: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GnomeTitleEntryWire {
    pub window_id: u64,
    // A missing field must never be mistaken for explicit absence (#109).
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub title: Option<String>,
}

/// Wire representation of a GNOME accelerator / modal key binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct GnomeBindingWire {
    pub id: u32,
    pub raw_notation: String,
    pub gtk_accelerator: Option<String>,
    pub gdk_keyval: u32,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    #[serde(rename = "super")]
    pub super_key: bool,
    pub repeatable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GnomeShowMoveWire {
    pub window_id: u64,
    pub tx_gen: u64,
    pub unhide: bool,
    pub target_rect: Rect,
    pub is_floating: bool,
    pub is_native_fullscreen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GnomeHideWire {
    pub window_id: u64,
    pub tx_gen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GnomeFocusWire {
    pub window_id: Option<u64>,
    pub focus_gen: u64,
    pub raise: bool,
}

/// Commands sent from `aerogrid-daemon` to `bridges/gnome-shell/extension.js`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DaemonToGnomeBridge {
    ShowAndMove {
        ops: Vec<GnomeShowMoveWire>,
    },
    HideAndFocus {
        hides: Vec<GnomeHideWire>,
        focus: Option<GnomeFocusWire>,
    },
    WarpPointer {
        point: Point,
    },
    SetBindings {
        token: u64,
        mode: String,
        use_modal_grab: bool,
        bindings: Vec<GnomeBindingWire>,
    },
    CloseWindow {
        token: u64,
        window_id: u64,
    },
    FetchTitles {
        token: u64,
        window_ids: Vec<u64>,
    },
    DumpDebugInfo {
        token: u64,
        window_id: u64,
    },
    QueryPointer {
        token: u64,
    },
    SetNativeWindowState {
        token: u64,
        window_id: u64,
        op: String,
        fullscreen: Option<bool>,
    },
    UpdateRuntimeConfig {
        wm_active: bool,
        focus_follows_mouse: bool,
    },
    UpdateTrayState {
        state: Box<TrayMenuState>,
    },
    RequestFullRefresh {
        epoch: u64,
    },
    ActivateWindow {
        window_id: Option<u64>,
        pid: u32,
    },
    RestoreAll {
        token: u64,
    },
}

/// Parses a single GNOME bridge NDJSON line with strict `MAX_BRIDGE_FRAME_BYTES` enforcement.
pub fn parse_gnome_line(line: &[u8]) -> Result<GnomeBridgeToDaemon, String> {
    if line.len() > MAX_BRIDGE_FRAME_BYTES {
        return Err(format!(
            "GNOME bridge frame exceeds {MAX_BRIDGE_FRAME_BYTES} bytes"
        ));
    }
    serde_json::from_slice(line).map_err(|err| format!("invalid GNOME bridge JSON: {err}"))
}

// --- KDE Plasma 6 KWin Bridge Pure String-Signature JSON Wire Types (`R1-C1`) ---

/// Sanitized `KWin` Plasma 6 window snapshot matching `bridges/kwin-plasma6/contents/ui/main.qml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct KWinWindowWire {
    pub internal_id: String,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub resource_class: String,
    #[serde(default)]
    pub resource_name: String,
    #[serde(default)]
    pub desktop_file_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub normal_window: bool,
    #[serde(default)]
    pub dialog: bool,
    #[serde(default)]
    pub utility: bool,
    #[serde(default)]
    pub popup_window: bool,
    #[serde(default)]
    pub special_window: bool,
    #[serde(default)]
    pub splash: bool,
    #[serde(default)]
    pub dock: bool,
    #[serde(default)]
    pub desktop_window: bool,
    #[serde(default)]
    pub notification: bool,
    #[serde(default)]
    pub osd: bool,
    #[serde(default)]
    pub skip_taskbar: bool,
    #[serde(default)]
    pub internal_window: bool,
    #[serde(default)]
    pub transient: bool,
    #[serde(default = "default_true")]
    pub moveable: bool,
    #[serde(default = "default_true")]
    pub resizeable: bool,
    #[serde(default)]
    pub full_screen: bool,
    #[serde(default)]
    pub minimized: bool,
    #[serde(default)]
    pub hidden_by_aerogrid: Option<bool>,
    #[serde(default)]
    pub is_xwayland: bool,
    #[serde(default)]
    pub activities: Vec<String>,
    #[serde(default)]
    pub current_activity: Option<String>,
    #[serde(default)]
    pub wm_role: Option<String>,
    #[serde(default)]
    pub is_above: bool,
    #[serde(default)]
    pub min_width: Option<u32>,
    #[serde(default)]
    pub min_height: Option<u32>,
    #[serde(default)]
    pub max_width: Option<u32>,
    #[serde(default)]
    pub max_height: Option<u32>,
    #[serde(default)]
    pub frame: Rect,
}

// Only absence is legacy. Reject explicit null and values QML cannot represent exactly.
fn batch_number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let n = u64::deserialize(d)?;
    if n > (1 << 53) - 1 {
        return Err(serde::de::Error::custom("unsafe KWin batch number"));
    }
    Ok(Some(n))
}

/// Request JSON passed to `org.aerogrid.KWinBridge.PollCommands(s request_json) -> s`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KWinPollRequest {
    #[serde(
        default,
        deserialize_with = "batch_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub batch_floor: Option<u64>,
    pub bridge_id: String,
    #[serde(default)]
    pub daemon_epoch: u64,
    #[serde(default)]
    pub last_ack_seq: u64,
    #[serde(default)]
    pub monitors: Option<Vec<WaylandMonitorWire>>,
    #[serde(default)]
    pub windows: Option<Vec<KWinWindowWire>>,
}

/// Response JSON returned by `org.aerogrid.KWinBridge.PollCommands(s) -> s`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KWinPollResponse {
    pub daemon_epoch: u64,
    pub seq: u64,
    #[serde(default)]
    pub superseded: bool,
    #[serde(default)]
    pub resync_required: bool,
    pub commands: Vec<KWinCommand>,
}

/// Request JSON passed to `org.aerogrid.KWinBridge.PushEventBatch(s batch_json) -> b`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KWinEventBatchRequest {
    #[serde(
        default,
        deserialize_with = "batch_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub batch_seq: Option<u64>,
    pub bridge_id: String,
    #[serde(default)]
    pub daemon_epoch: u64,
    #[serde(default)]
    pub events: Vec<KWinBridgeEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KWinTitleEntryWire {
    pub internal_id: String,
    pub title: Option<String>,
}

/// Events batched from `bridges/kwin-plasma6/contents/ui/main.qml` into `aerogrid-daemon`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum KWinBridgeEvent {
    FullSnapshot {
        monitors: Vec<WaylandMonitorWire>,
        windows: Vec<KWinWindowWire>,
    },
    MonitorsChanged {
        monitors: Vec<WaylandMonitorWire>,
    },
    WindowCreated {
        window: Box<KWinWindowWire>,
    },
    WindowDestroyed {
        internal_id: String,
    },
    WindowFocused {
        internal_id: Option<String>,
    },
    WindowGeometryObserved {
        internal_id: String,
        #[serde(
            default,
            deserialize_with = "batch_number",
            skip_serializing_if = "Option::is_none"
        )]
        tx_gen: Option<u64>,
        rect: Rect,
        #[serde(default)]
        left_mouse_down: bool,
    },
    WindowTitleChanged {
        internal_id: String,
        title: String,
    },
    WindowStateChanged {
        internal_id: String,
        #[serde(default)]
        is_native_fullscreen: Option<bool>,
        #[serde(default)]
        is_minimized: Option<bool>,
    },
    ExternalActivateWindowRequested {
        internal_id: String,
    },
    UserDragStarted {
        internal_id: String,
        gesture_id: Option<u64>,
    },
    UserDragEnded {
        #[serde(default)]
        move_only: bool,
        internal_id: String,
        gesture_id: Option<u64>,
        final_rect: Rect,
    },
    HotkeyTriggered {
        binding_id: u32,
    },
    TrayAction {
        action: String,
        #[serde(default)]
        workspace: Option<String>,
    },
    ModalAck {
        token: u64,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
    FrameApplied {
        internal_id: String,
        tx_gen: u64,
        observed_rect: Rect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restored_hide: Option<u64>,
    },
    WindowHidden {
        internal_id: String,
        tx_gen: u64,
    },
    WindowGone {
        internal_id: String,
        tx_gen: u64,
    },
    FocusApplied {
        focus_gen: u64,
        // Only explicit null confirms desktop focus; omission is malformed.
        #[serde(deserialize_with = "Deserialize::deserialize")]
        internal_id: Option<String>,
    },
    CloseResult {
        token: u64,
        closed: bool,
        #[serde(default)]
        error: Option<String>,
    },
    TitlesResult {
        token: u64,
        entries: Vec<KWinTitleEntryWire>,
    },
    DebugInfoResult {
        token: u64,
        info: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    NativeWindowStateResult {
        token: u64,
        changed: bool,
        active: bool,
        #[serde(default)]
        error: Option<String>,
    },
    RestoreSummary {
        token: u64,
        restored: usize,
        failed: usize,
        #[serde(default)]
        releases: std::collections::BTreeMap<String, u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KWinShowMoveWire {
    pub internal_id: String,
    pub tx_gen: u64,
    pub unhide: bool,
    pub target_rect: Rect,
    pub is_floating: bool,
    pub is_native_fullscreen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KWinHideWire {
    pub internal_id: String,
    pub tx_gen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KWinFocusWire {
    pub internal_id: Option<String>,
    pub focus_gen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct KWinModalBindingWire {
    pub id: u32,
    pub qt_key: i32,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    #[serde(rename = "super")]
    pub super_key: bool,
    #[serde(default)]
    pub keypad: bool,
    pub repeatable: bool,
}

/// Commands dispatched from `aerogrid-daemon` to `bridges/kwin-plasma6/contents/ui/main.qml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum KWinCommand {
    ShowAndMove {
        ops: Vec<KWinShowMoveWire>,
    },
    HideAndFocus {
        hides: Vec<KWinHideWire>,
        focus: Option<KWinFocusWire>,
    },
    CloseWindow {
        token: u64,
        internal_id: String,
    },
    FetchTitles {
        token: u64,
        internal_ids: Vec<String>,
    },
    DumpDebugInfo {
        token: u64,
        internal_id: String,
    },
    SetNativeWindowState {
        token: u64,
        internal_id: String,
        op: String,
        fullscreen: Option<bool>,
    },
    UpdateRuntimeConfig {
        wm_active: bool,
        kde_modal_overlay: bool,
    },
    EnterModalOverlay {
        token: u64,
        bindings: Vec<KWinModalBindingWire>,
    },
    ExitModalOverlay,
    RequestFullRefresh {
        epoch: u64,
    },
    ActivateWindow {
        internal_id: Option<String>,
        pid: u32,
    },
    RestoreAll {
        token: u64,
    },
}

/// Parses a `KWin` `PollCommands` JSON string enforcing the `1 MiB` frame ceiling.
pub fn parse_kwin_poll_request(raw: &str) -> Result<KWinPollRequest, String> {
    if raw.len() > MAX_BRIDGE_FRAME_BYTES {
        return Err(format!(
            "KWin PollCommands request exceeds {MAX_BRIDGE_FRAME_BYTES} bytes"
        ));
    }
    serde_json::from_str(raw).map_err(|err| format!("invalid KWin PollCommands JSON: {err}"))
}

/// Parses a `KWin` `PushEventBatch` JSON string enforcing both `1 MiB` byte cap and `4096` event cap.
pub fn parse_kwin_event_batch(raw: &str) -> Result<KWinEventBatchRequest, String> {
    if raw.len() > MAX_BRIDGE_FRAME_BYTES {
        return Err(format!(
            "KWin PushEventBatch payload exceeds {MAX_BRIDGE_FRAME_BYTES} bytes"
        ));
    }
    let batch: KWinEventBatchRequest = serde_json::from_str(raw)
        .map_err(|err| format!("invalid KWin PushEventBatch JSON: {err}"))?;
    if batch.batch_seq == Some(0) {
        return Err("KWin batch_seq must be positive".into());
    }
    if batch.events.len() > MAX_KWIN_BATCH_EVENTS {
        return Err(format!(
            "KWin PushEventBatch contains {} events (max {MAX_KWIN_BATCH_EVENTS})",
            batch.events.len()
        ));
    }
    Ok(batch)
}

/// Maps wire tray action strings emitted by GNOME/KDE bridges into [`TrayAction`].
#[must_use]
pub fn parse_wire_tray_action(action: &str, workspace: Option<String>) -> Option<TrayAction> {
    match action {
        "ExitModeToMain" => Some(TrayAction::ExitModeToMain),
        "ToggleEnable" => Some(TrayAction::ToggleEnable),
        "ReloadConfig" => Some(TrayAction::ReloadConfig),
        "SwitchWorkspace" => workspace.map(TrayAction::SwitchWorkspace),
        "RecoverWindows" => Some(TrayAction::RecoverWindows),
        "Quit" => Some(TrayAction::Quit),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn kwin_batch_numbers_are_optional_safe_integers() {
        for value in ["null", "-1", "1.5", "9007199254740992"] {
            assert!(parse_kwin_event_batch(&format!(r#"{{"bridge_id":"b","events":[{{"type":"WindowGeometryObserved","internal_id":"a","rect":{{"x":0,"y":0,"width":1,"height":1}},"tx_gen":{value}}}]}}"#)).is_err());
            assert!(
                parse_kwin_event_batch(&format!(r#"{{"bridge_id":"b","batch_seq":{value}}}"#))
                    .is_err()
            );
            assert!(
                parse_kwin_poll_request(&format!(r#"{{"bridge_id":"b","batch_floor":{value}}}"#))
                    .is_err()
            );
        }
        assert!(parse_kwin_event_batch(r#"{"bridge_id":"b","batch_seq":0}"#).is_err());
        assert!(
            parse_kwin_event_batch(r#"{"bridge_id":"b","batch_seq":9007199254740991}"#).is_ok()
        );
        assert!(parse_kwin_poll_request(r#"{"bridge_id":"b","batch_floor":0}"#).is_ok());
    }

    #[test]
    fn omitted_gnome_title_is_not_proof_of_absence() {
        assert!(
            parse_gnome_line(br#"{"type":"TitlesResult","token":1,"entries":[{"window_id":42}]}"#)
                .is_err()
        );
    }

    #[test]
    fn gnome_and_kwin_parsers_enforce_1mib_and_4096_event_caps() {
        let huge = vec![b' '; MAX_BRIDGE_FRAME_BYTES + 1];
        assert!(parse_gnome_line(&huge).is_err());

        let huge_str = " ".repeat(MAX_BRIDGE_FRAME_BYTES + 1);
        assert!(parse_kwin_poll_request(&huge_str).is_err());
        assert!(parse_kwin_event_batch(&huge_str).is_err());

        let many = KWinEventBatchRequest {
            batch_seq: None,
            bridge_id: "b1".to_owned(),
            daemon_epoch: 1,
            events: (0..=MAX_KWIN_BATCH_EVENTS)
                .map(|i| KWinBridgeEvent::WindowDestroyed {
                    internal_id: format!("w-{i}"),
                })
                .collect(),
        };
        let raw = serde_json::to_string(&many).expect("serialize");
        assert!(parse_kwin_event_batch(&raw).is_err());
    }

    #[test]
    fn gnome_binding_wire_serializes_super_key_name_compatibly() {
        let binding = GnomeBindingWire {
            id: 7,
            raw_notation: "super-h".to_owned(),
            gtk_accelerator: Some("<Super>h".to_owned()),
            gdk_keyval: 0x0068,
            shift: false,
            ctrl: false,
            alt: false,
            super_key: true,
            repeatable: true,
        };
        let encoded = serde_json::to_string(&binding).expect("serialize");
        assert!(
            encoded.contains("\"super\":true"),
            "GNOME extension reads `b.super`; got: {encoded}"
        );
        assert!(
            !encoded.contains("super_key"),
            "wire format must use `super`, not `super_key`: {encoded}"
        );
        let decoded: GnomeBindingWire = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, binding);

        let msg = DaemonToGnomeBridge::WarpPointer {
            point: Point::new(100, 200),
        };
        let warp_encoded = serde_json::to_string(&msg).expect("serialize");
        assert!(warp_encoded.contains("\"type\":\"WarpPointer\""));
    }

    #[test]
    fn activate_window_commands_roundtrip_for_kwin_and_gnome() {
        for kwin_cmd in [
            KWinCommand::ActivateWindow {
                internal_id: Some("{1234-5678}".to_owned()),
                pid: 4242,
            },
            KWinCommand::ActivateWindow {
                internal_id: None,
                pid: 99,
            },
        ] {
            let encoded = serde_json::to_string(&kwin_cmd).expect("serialize kwin ActivateWindow");
            assert!(encoded.contains("\"type\":\"ActivateWindow\""));
            let decoded: KWinCommand =
                serde_json::from_str(&encoded).expect("deserialize kwin ActivateWindow");
            assert_eq!(decoded, kwin_cmd);
        }

        for gnome_cmd in [
            DaemonToGnomeBridge::ActivateWindow {
                window_id: Some(77),
                pid: 4242,
            },
            DaemonToGnomeBridge::ActivateWindow {
                window_id: None,
                pid: 99,
            },
        ] {
            let encoded =
                serde_json::to_string(&gnome_cmd).expect("serialize gnome ActivateWindow");
            assert!(encoded.contains("\"type\":\"ActivateWindow\""));
            let decoded: DaemonToGnomeBridge =
                serde_json::from_str(&encoded).expect("deserialize gnome ActivateWindow");
            assert_eq!(decoded, gnome_cmd);
        }
    }
}
