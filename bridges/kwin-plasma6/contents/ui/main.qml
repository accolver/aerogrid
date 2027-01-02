// AeroGrid KDE Plasma 6 (6.0-6.6+) KWin Declarative Bridge (`TDD.md §8.3`, `AGENTS.md §4`).
//
// Hard invariants enforced here:
// - Pure string-signature D-Bus RPCs (`PollCommands(s)->s`, `PushEventBatch(s)->b`, `R1-C1`).
// - Avoids the non-Q_INVOKABLE `window.moveResize` method; clears `tile = null` + `setMaximize(false, false)`
//   before assigning rounded `Qt.rect(...)` to `window.frameGeometry` (`R1-C7`).
// - Filters `window.internalWindow === true` from managed windows (`R1-H8`).
// - Saves & restores `{ skipTaskbar, skipSwitcher, skipPager }` per `internalId` (`R1-H8`).
// - Serialized orphan-only `org.kde.kglobalaccel` cleanup + window unminimize after >3s daemon loss (`R1-C2`, `R1-M6`).
// - Guards `workspace.desktops.length > 0` and `!win.deleted && !win.minimized` inside `Qt.callLater()` (`R1-M4`).

import QtQuick
import QtQuick.Window
import org.kde.kwin as KWin

Item {
    id: root

    property string bridgeId: "kwin-" + Date.now() + "-" + Math.floor(Math.random() * 1000000)
    // Strictly `double` (safe up to 2^53 - 1) so 41-bit Unix-ms `u64` epochs NEVER truncate to
    // signed 32-bit `qint32` (`R1-C2`)!
    property double daemonEpoch: 0
    property int recoveryAttempts: 0
    property double lastAckSeq: 0
    property bool connected: false
    property var connectionToken: ({})
    property bool wmActive: false
    property bool modalOverlayEnabled: false
    property bool pollInFlight: false
    property bool pushInFlight: false
    property double batchSerial: 0
    property double snapshotFloor: 0
    property double latestFocusGen: 0
    property double focusFence: 0
    property string inFlightBatch: ""
    property bool inFlightGrabRisk: false
    property bool reconcilePending: false
    property int pushFailCount: 0
    property var pendingEvents: []
    property double gestureSerial: 0
    property var trackedWindows: ({})       // internalId -> KWin Window
    property var windowSignals: ({})        // internalId -> registration and exact signal handlers
    readonly property var lifetime: ({ live: true })
    property var hiddenSavedFlags: ({})     // internalId -> { skipTaskbar, skipSwitcher, skipPager }
    property var modalBindings: []
    property var preModalWindow: null
    property var modalSession: null
    property double modalGeneration: 0
    property double pendingModalToken: 0
    readonly property string modalOverlayTitle: "__aerogrid_modal_overlay__"

    // Serialized orphan-only KGlobalAccel cleanup state (`R1-C2`, `R1-M6`)
    property var cleanupRun: null
    property bool cleanupWanted: false
    property bool cleanupSuperseded: false

    // --- D-Bus Long-Poll (`PollCommands(s) -> s`) & Batched Events (`PushEventBatch(s) -> b`) ---

    KWin.DBusCall {
        id: pollCall
        service: "org.aerogrid.KWinBridge"
        path: "/org/aerogrid/KWinBridge"
        dbusInterface: "org.aerogrid.KWinBridge"
        method: "PollCommands"

        onFinished: (replyArgs) => {
            root.pollInFlight = false;
            let envelope = null;
            if (replyArgs && typeof replyArgs[0] === "string") {
                try {
                    envelope = JSON.parse(replyArgs[0]);
                } catch (err) {
                    console.warn("AeroGrid KWin bridge failed to parse PollCommands JSON:", err);
                }
            }
            // A transport success alone does not acknowledge a snapshot.
            if (!envelope || !Number.isSafeInteger(envelope.daemon_epoch) || envelope.daemon_epoch <= 0 ||
                    !Number.isSafeInteger(envelope.seq) || envelope.seq < 0 ||
                    typeof envelope.superseded !== "boolean" || typeof envelope.resync_required !== "boolean" ||
                    !Array.isArray(envelope.commands)) {
                root.pollFailed();
                return;
            }
            disconnectRestoreTimer.stop();
            root.cleanupSuperseded = envelope.superseded;
            root.cleanupWanted = false;
            cleanupRetryTimer.stop();
            if (envelope.superseded) {
                if (root.cleanupRun) root.pumpCleanup();
                root.connected = false;
                if (root.modalSession) root.closeModalOverlay();
                reconnectTimer.start();
                return;
            }
            root.recoveryAttempts = 0;
            if (!root.connected) root.connectionToken = {};
            root.connected = true;
            if (root.cleanupRun) root.pumpCleanup();
            try {
                root.handlePollEnvelope(envelope);
            } catch (err) {
                console.warn("AeroGrid KWin bridge failed to process PollCommands:", err);
            }
            Qt.callLater(root.startPoll);
        }

        onFailed: () => root.pollFailed()
    }

    KWin.DBusCall {
        id: pushCall
        service: "org.aerogrid.KWinBridge"
        path: "/org/aerogrid/KWinBridge"
        dbusInterface: "org.aerogrid.KWinBridge"
        method: "PushEventBatch"

        onFinished: (replyArgs) => {
            root.pushInFlight = false;
            const accepted = replyArgs && replyArgs.length === 1 && replyArgs[0] === true;
            if (root.inFlightGrabRisk && !accepted) {
                root.reconcilePending = true;
            }
            root.inFlightGrabRisk = false;
            root.inFlightBatch = "";
            root.pushFailCount = 0;
            if (root.pendingEvents.length > 0) {
                Qt.callLater(root.flushEvents);
            }
        }

        onFailed: () => {
            root.pushInFlight = false;
            // A lost reply may follow successful delivery. Keep the exact
            // serialized payload separate from events queued during the call.
            if (root.connected && !root.reconcilePending && root.inFlightBatch.length > 0 && root.pushFailCount < 3) {
                root.pushFailCount++;
            } else {
                if (root.inFlightGrabRisk) {
                    root.reconcilePending = true;
                }
                root.inFlightGrabRisk = false;
                root.inFlightBatch = "";
                root.pushFailCount = 0;
            }
            if (root.connected && (root.inFlightBatch || root.pendingEvents.length > 0) && !eventBatchTimer.running) {
                eventBatchTimer.start();
            }
        }
    }

    // --- Serialized KGlobalAccel orphan cleanup (`R1-C2`, `R1-M6`) ---

    KWin.DBusCall {
        id: cleanupGetCompCall
        service: "org.kde.kglobalaccel"
        path: "/kglobalaccel"
        dbusInterface: "org.kde.KGlobalAccel"
        method: "getComponent"

        onFinished: (replyArgs) => root.cleanupReply(replyArgs)
        onFailed: () => root.cleanupReply(null)
    }

    KWin.DBusCall {
        id: cleanupNamesCall
        service: "org.kde.kglobalaccel"
        dbusInterface: "org.kde.kglobalaccel.Component"
        method: "shortcutNames"
        onFinished: (replyArgs) => root.cleanupReply(replyArgs)
        onFailed: () => root.cleanupReply(null)
    }

    KWin.DBusCall {
        id: cleanupOwnerCall
        service: "org.freedesktop.DBus"
        path: "/org/freedesktop/DBus"
        dbusInterface: "org.freedesktop.DBus"
        method: "NameHasOwner"
        onFinished: (replyArgs) => root.cleanupReply(replyArgs)
        onFailed: () => root.cleanupReply(null)
    }

    KWin.DBusCall {
        id: cleanupUnregCall
        service: "org.kde.kglobalaccel"
        path: "/kglobalaccel"
        dbusInterface: "org.kde.KGlobalAccel"
        method: "unregister"
        onFinished: (replyArgs) => root.cleanupReply(replyArgs)
        onFailed: () => root.cleanupReply(null)
    }

    Timer {
        id: cleanupRetryTimer
        interval: 5000
        repeat: false
        onTriggered: root.startKGlobalAccelCleanup()
    }

    Timer {
        id: reconnectTimer
        interval: 1000
        repeat: false
        onTriggered: root.startPoll()
    }

    Timer {
        id: disconnectRestoreTimer
        interval: 3000
        repeat: false
        onTriggered: {
            if (!root.connected) {
                const sameSession = root.recoveryFence();
                root.wmActive = false;
                if (!sameSession() || root.connected) return;
                root.closeModalOverlay();
                if (!sameSession() || root.connected) return;
                root.restoreAllHiddenSync();
                if (!sameSession() || root.connected) return;
                root.startKGlobalAccelCleanup();
                if (!sameSession() || root.connected) return;
                root.recoveryAttempts++;
                if (root.recoveryAttempts < 3 && root.outstandingRestores()) {
                    disconnectRestoreTimer.restart();
                }
            }
        }
    }

    Timer {
        id: eventBatchTimer
        interval: 8
        repeat: false
        onTriggered: root.flushEvents()
    }

    // Debounce monitor/workArea/dock strut geometry changes (`250 ms`, `R1-H3`).
    Timer {
        id: monitorDebounceTimer
        interval: 250
        repeat: false
        onTriggered: {
            root.queueEvent({
                type: "MonitorsChanged",
                monitors: root.snapshotMonitors()
            });
        }
    }

    Timer {
        id: modalFocusTimer
        interval: 500
        repeat: false
        onTriggered: {
            if (root.modalSession && !root.modalSession.captured) {
                root.dismissModalOverlay();
            }
        }
    }

    // KWin's InternalWindow rejects normal activation. Qt.Popup requests a
    // popup grab, so PopupInputFilter routes keyboard events to this QWindow.
    Window {
        id: modalOverlay
        // The script root Item has no visible window. Disable Qt Quick's
        // implicit transient parenting so the popup can show independently.
        transientParent: null
        title: root.modalOverlayTitle
        visible: false
        width: 180
        height: 32
        x: 0
        y: 0
        opacity: 0.92
        flags: Qt.Popup | Qt.FramelessWindowHint | Qt.WindowStaysOnTopHint
        color: "#1e242b"

        onActiveChanged: {
            if (active) root.ackModalOverlayFocus();
            else if (root.modalSession && root.modalSession.captured) root.dismissModalOverlay();
        }
        onVisibleChanged: {
            // KWin closes the popup on outside clicks and native focus changes.
            if (!visible) root.dismissModalOverlay();
        }

        Item {
            id: modalKeys
            onActiveFocusChanged: {
                if (activeFocus) root.ackModalOverlayFocus();
                else if (root.modalSession && root.modalSession.captured) root.dismissModalOverlay();
            }
            anchors.fill: parent
            focus: true

            Text {
                anchors.centerIn: parent
                text: "SERVICE MODE"
                color: "#e6edf3"
                font.pixelSize: 12
                font.bold: true
                font.letterSpacing: 1
            }

            Keys.onPressed: (event) => {
                if (!root.modalSession || !root.modalSession.captured || !modalOverlay.visible ||
                        !modalOverlay.active || !modalKeys.activeFocus) return;
                const isRepeat = Boolean(event.isAutoRepeat);
                const mods = event.modifiers;
                const wantShift = Boolean(mods & Qt.ShiftModifier);
                const wantCtrl = Boolean(mods & Qt.ControlModifier);
                const wantAlt = Boolean(mods & Qt.AltModifier);
                const wantSuper = Boolean(mods & Qt.MetaModifier);
                const wantKeypad = Boolean(mods & Qt.KeypadModifier);
                const normalizedKey = root.normalizeModalQtKey(event.key, wantShift);

                for (let i = 0; i < root.modalBindings.length; i++) {
                    const b = root.modalBindings[i];
                    if (
                        b.qt_key === normalizedKey &&
                        Boolean(b.shift) === wantShift &&
                        Boolean(b.ctrl) === wantCtrl &&
                        Boolean(b.alt) === wantAlt &&
                        Boolean(b.super) === wantSuper &&
                        Boolean(b.keypad) === wantKeypad
                    ) {
                        if (!isRepeat || b.repeatable) {
                            root.queueEvent({ type: "HotkeyTriggered", binding_id: b.id });
                        }
                        event.accepted = true;
                        return;
                    }
                }
                if (event.key === Qt.Key_Escape) {
                    root.dismissModalOverlay();
                    event.accepted = true;
                }
            }
        }
    }

    // --- KWin Workspace Signal Wiring ---

    // KWin 6.3+ exposes priority independently of screen geometry.
    Connections {
        target: KWin.Workspace
        enabled: workspaceSignals.enabled
        ignoreUnknownSignals: true
        function onScreenOrderChanged() {
            monitorDebounceTimer.restart();
        }
    }

    Connections {
        id: workspaceSignals
        target: KWin.Workspace

        function onWindowAdded(win) {
            root.trackWindow(win, true);
        }

        function onWindowRemoved(win) {
            if (!win || !win.internalId || root.isInternalOverlay(win)) {
                return;
            }
            const id = String(win.internalId);
            if (root.trackedWindows[id] !== win) {
                return;
            }
            root.disconnectWindow(id);
            delete root.trackedWindows[id];
            delete root.hiddenSavedFlags[id];
            if (win.dock) {
                monitorDebounceTimer.restart();
                return;
            }
            root.queueEvent({ type: "WindowDestroyed", internal_id: id });
        }

        function onWindowActivated(win) {
            if (win && root.isInternalOverlay(win)) {
                return;
            }
            root.queueEvent({
                type: "WindowFocused",
                internal_id: win && win.internalId ? String(win.internalId) : null
            });
        }

        function onScreensChanged() {
            monitorDebounceTimer.restart();
        }

        function onVirtualScreenGeometryChanged() {
            monitorDebounceTimer.restart();
        }

        function onCurrentDesktopChanged() {
            if (!root.wmActive) {
                return;
            }
            const desktops = KWin.Workspace.desktops;
            if (desktops && desktops.length > 0 && KWin.Workspace.currentDesktop !== desktops[0]) {
                KWin.Workspace.currentDesktop = desktops[0];
            }
        }
    }

    Component.onCompleted: {
        // DeclarativeScriptWorkspaceWrapper exposes a QQmlListProperty.
        const existing = KWin.Workspace.windows;
        for (let i = 0; i < existing.length; i++) {
            root.trackWindow(existing[i], false);
        }
        root.startPoll();
    }

    Component.onDestruction: {
        // Native windows outlive the script. Fence queued calls before any
        // disconnect or synchronous restore, retaining the windows themselves.
        root.lifetime.live = false;
        workspaceSignals.enabled = false;
        root.retryFlagRepairs();
        const ids = Object.keys(root.windowSignals);
        for (let i = 0; i < ids.length; i++) {
            root.disconnectWindow(ids[i]);
        }
        root.closeModalOverlay();
        root.restoreAllHiddenSync();
    }

    // --- Helpers ---

    function roundRect(r) {
        if (!r) {
            return { x: 0, y: 0, width: 0, height: 0 };
        }
        return {
            x: Math.round(Number(r.x) || 0),
            y: Math.round(Number(r.y) || 0),
            width: Math.max(0, Math.round(Number(r.width) || 0)),
            height: Math.max(0, Math.round(Number(r.height) || 0))
        };
    }

    function snapshotMonitors() {
        const screens = KWin.Workspace.screens || [];
        // Older wrappers lack screenOrder. Skip stale outputs during hotplug
        // without reordering screens (which would renumber monitor IDs).
        const order = typeof KWin.Workspace.screenOrder === "undefined"
            ? [] : KWin.Workspace.screenOrder || [];
        let primary = 0;
        for (const candidate of order) {
            if (candidate) {
                const index = screens.indexOf(candidate);
                if (index >= 0) {
                    primary = index;
                    break;
                }
            }
        }
        const desktops = KWin.Workspace.desktops || [];
        const desktop0 = desktops.length > 0 ? desktops[0] : null;
        const out = [];
        for (let i = 0; i < screens.length; i++) {
            const s = screens[i];
            const rect = roundRect(s.geometry);
            let workArea = rect;
            if (desktop0) {
                try {
                    workArea = roundRect(
                        KWin.Workspace.clientArea(KWin.Workspace.MaximizeArea, s, desktop0)
                    );
                } catch (_err) {
                    workArea = rect;
                }
            }
            const scale = Number(s.devicePixelRatio || 1.0);
            out.push({
                id: s.name ? "kde-" + String(s.name) : "kde-mon-" + i,
                name: s.name ? String(s.name) : "screen-" + i,
                is_primary: i === primary,
                rect: rect,
                work_area: workArea,
                scale_factor: isFinite(scale) && scale > 0 ? scale : 1.0
            });
        }
        return out;
    }

    function normalizeModalQtKey(key, shiftHeld) {
        if (!shiftHeld) {
            return key;
        }
        switch (key) {
            case Qt.Key_Exclam: return Qt.Key_1;
            case Qt.Key_At: return Qt.Key_2;
            case Qt.Key_NumberSign: return Qt.Key_3;
            case Qt.Key_Dollar: return Qt.Key_4;
            case Qt.Key_Percent: return Qt.Key_5;
            case Qt.Key_AsciiCircum: return Qt.Key_6;
            case Qt.Key_Ampersand: return Qt.Key_7;
            case Qt.Key_Asterisk: return Qt.Key_8;
            case Qt.Key_ParenLeft: return Qt.Key_9;
            case Qt.Key_ParenRight: return Qt.Key_0;
            case Qt.Key_Underscore: return Qt.Key_Minus;
            case Qt.Key_Plus: return Qt.Key_Equal;
            case Qt.Key_BraceLeft: return Qt.Key_BracketLeft;
            case Qt.Key_BraceRight: return Qt.Key_BracketRight;
            case Qt.Key_Bar: return Qt.Key_Backslash;
            case Qt.Key_Colon: return Qt.Key_Semicolon;
            case Qt.Key_QuoteDbl: return Qt.Key_Apostrophe;
            case Qt.Key_Less: return Qt.Key_Comma;
            case Qt.Key_Greater: return Qt.Key_Period;
            case Qt.Key_Question: return Qt.Key_Slash;
            case Qt.Key_AsciiTilde: return Qt.Key_QuoteLeft;
            default: return key;
        }
    }

    function setOwnedMinimized(win, id, value) {
        // KWin can notify synchronously inside the setter. Record this edge
        // on the listener itself, not in a churned UUID dictionary (#126).
        // Destruction restores windows after disconnecting their listeners.
        const registration = root.windowSignals[id];
        const previous = registration && registration.expected;
        if (registration) {
            registration.minimized = value;
            registration.expected = value;
        }
        try {
            win.minimized = value;
        } finally {
            if (registration && registration.live && !win.deleted) {
                const observed = registration.expected === null;
                registration.expected = previous;
                if (observed) {
                    // A nested opposite edge may still be awaiting its signal.
                    registration.observeMinimized();
                } else {
                    // No signal: read back a refused or deferred write.
                    registration.minimized = Boolean(win.minimized);
                }
            }
        }
    }

    function snapshotWindow(win) {
        const id = String(win.internalId);
        const activities = Array.isArray(win.activities) ? win.activities.slice() : [];
        const curAct = KWin.Workspace.currentActivity ? String(KWin.Workspace.currentActivity) : null;
        // Detect XWayland safely on Plasma 6 (`win.x11Window` / `win.windowId > 0`, `R1-H3`).
        const isXwayland = Boolean(
            win.x11Window !== undefined
                ? win.x11Window
                : (win.x11Client !== undefined
                    ? win.x11Client
                    : (typeof win.windowId === "number" && win.windowId > 0))
        );
        const minSize = win.minSize;
        const maxSize = win.maxSize;
        return {
            internal_id: id,
            pid: Math.max(0, Number(win.pid || 0)),
            resource_class: win.resourceClass ? String(win.resourceClass) : "",
            resource_name: win.resourceName ? String(win.resourceName) : "",
            desktop_file_name: win.desktopFileName ? String(win.desktopFileName) : "",
            title: win.caption ? String(win.caption) : "",
            normal_window: Boolean(win.normalWindow),
            // Modal windows can still carry the normal window type.
            dialog: Boolean(win.dialog || win.modal),
            utility: Boolean(win.utility),
            popup_window: Boolean(win.popupWindow),
            special_window: Boolean(win.specialWindow),
            splash: Boolean(win.splash),
            dock: Boolean(win.dock),
            desktop_window: Boolean(win.desktopWindow),
            notification: Boolean(win.notification),
            osd: Boolean(win.onScreenDisplay),
            skip_taskbar: Boolean(win.skipTaskbar),
            internal_window: Boolean(win.internalWindow),
            transient: Boolean(win.transient),
            moveable: Boolean(win.moveable),
            resizeable: Boolean(win.resizeable),
            full_screen: Boolean(win.fullScreen),
            minimized: Boolean(win.minimized),
            hidden_by_aerogrid: Boolean(root.hiddenSavedFlags[id]),
            is_xwayland: isXwayland,
            activities: activities,
            current_activity: curAct,
            wm_role: win.windowRole ? String(win.windowRole) : null,
            is_above: Boolean(win.keepAbove),
            min_width: minSize && minSize.width > 0 ? Math.round(minSize.width) : null,
            min_height: minSize && minSize.height > 0 ? Math.round(minSize.height) : null,
            max_width: maxSize && maxSize.width > 0 ? Math.round(maxSize.width) : null,
            max_height: maxSize && maxSize.height > 0 ? Math.round(maxSize.height) : null,
            frame: roundRect(win.frameGeometry)
        };
    }

    function disconnectWindow(id) {
        const registration = root.windowSignals[id];
        if (!registration) {
            return;
        }
        registration.live = false;
        delete root.windowSignals[id];
        for (const pair of registration.pairs) {
            try {
                pair.signal.disconnect(pair.handler);
            } catch (error) {
                // A deleted QObject may already have dropped its connections.
                // Continue retiring the other handlers and restoring windows.
            }
        }
        registration.pairs = [];
    }

    function pulsePending(registration, frame) {
        // true during preliminary writes; on an ambiguous retry, retain only
        // the unchanged native readback until the compositor actually moves.
        const pending = registration.pulsing;
        if (!pending || pending === true) return Boolean(pending);
        if (frame.x === pending.x && frame.y === pending.y
                && frame.width === pending.width && frame.height === pending.height) return true;
        registration.pulsing = false;
        return false;
    }

    function isModalOverlayWindow(win) {
        // Plasma 6.8 may expose neither internalWindow nor a caption on map.
        return Boolean(win && win.popupWindow && (String(win.resourceClass) === "kwin_wayland"
            || String(win.caption) === root.modalOverlayTitle));
    }

    function isInternalOverlay(win) {
        return Boolean(win && (win.internalWindow || root.isModalOverlayWindow(win)));
    }

    function hideOverlayChrome(win) {
        if (!win || win.deleted) {
            return;
        }
        try {
            win.skipTaskbar = true;
            win.skipSwitcher = true;
            win.skipPager = true;
        } catch (_err) {
            // Internal windows may expose read-only taskbar/switcher flags.
        }
    }

    function trackWindow(win, emitCreated) {
        const lifetime = root.lifetime;
        if (!lifetime.live || !win || !win.internalId) {
            return;
        }
        if (root.isInternalOverlay(win)) {
            if (root.isModalOverlayWindow(win)) {
                root.hideOverlayChrome(win);
            }
            return;
        }
        const id = String(win.internalId);
        if (root.trackedWindows[id]) {
            return;
        }
        root.trackedWindows[id] = win;
        const registration = {
            live: true, pairs: [], txGen: 0,
            minimized: Boolean(win.minimized), expected: null,
        };
        root.windowSignals[id] = registration;
        function listen(signal, callback) {
            const handler = () => {
                // Do not touch QObjects (including root) after retirement.
                if (lifetime.live && registration.live) {
                    callback();
                }
            };
            signal.connect(handler);
            registration.pairs.push({ signal: signal, handler: handler });
        }

        // Dock windows trigger debounced monitor workArea updates instead of window geometry events (`R1-H3`).
        if (win.dock) {
            listen(win.frameGeometryChanged, () => {
                if (!win.deleted) {
                    monitorDebounceTimer.restart();
                }
            });
            if (emitCreated) {
                monitorDebounceTimer.restart();
            }
            return;
        }

        listen(win.frameGeometryChanged, () => {
            if (win.deleted) {
                return;
            }
            const frame = win.frameGeometry;
            const stage = registration.stage;
            // Only the synchronous echo of our exact intermediate write.
            // Adjustments and callbacks from nested attempts are real evidence.
            if (stage && registration.attempt === stage.attempt && stage.current()
                    && frame.x === stage.rect.x && frame.y === stage.rect.y
                    && frame.width === stage.rect.width && frame.height === stage.rect.height) {
                return;
            }
            root.queueEvent({
                type: "WindowGeometryObserved",
                internal_id: id,
                // A damage pulse is not a configure. Even a delayed adjustment
                // after an interrupted pulse must not settle an unissued target.
                tx_gen: registration.pulsing && !win.move && !win.resize
                    && root.pulsePending(registration, frame) ? 0 : registration.txGen,
                rect: root.roundRect(frame),
                left_mouse_down: Boolean(win.move || win.resize)
            });
        });
        listen(win.captionChanged, () => {
            if (!win.deleted) {
                root.queueEvent({
                    type: "WindowTitleChanged",
                    internal_id: id,
                    title: win.caption ? String(win.caption) : ""
                });
            }
        });
        listen(win.fullScreenChanged, () => {
            if (!win.deleted) {
                root.queueEvent({
                    type: "WindowStateChanged",
                    internal_id: id,
                    is_native_fullscreen: Boolean(win.fullScreen)
                });
            }
        });
        registration.observeMinimized = () => {
            if (win.deleted) {
                return;
            }
            // Delayed or duplicate notifications also read the current
            // property. An opposite edge, even reentrantly, is external.
            const minimized = Boolean(win.minimized);
            if (registration.expected === minimized) {
                registration.expected = null;
            }
            if (registration.minimized === minimized) {
                return;
            }
            registration.minimized = minimized;
            if (root.hiddenSavedFlags[id]) {
                // A user re-minimize inside a restore takes ownership too.
                root.releaseHide(win, id);
                if (!minimized) {
                    root.queueEvent({ type: "ExternalActivateWindowRequested", internal_id: id });
                    return;
                }
            }
            root.queueEvent({ type: "WindowStateChanged", internal_id: id, is_minimized: minimized });
        };
        listen(win.minimizedChanged, registration.observeMinimized);
        let grab = 0;
        let moveOnly = false;
        listen(win.interactiveMoveResizeStarted, () => {
            if (!win.deleted) {
                // KWin clears both flags before finish. A detached tab can grow mid-move.
                moveOnly = win.move === true && win.resize === false;
                grab = ++root.gestureSerial;
                registration.lastGrab = grab;
                registration.pulsing = false;
                root.queueEvent({ type: "UserDragStarted", internal_id: id, gesture_id: grab });
            }
        });
        listen(win.interactiveMoveResizeFinished, () => {
            if (!win.deleted && grab !== 0) {
                root.queueEvent({
                    type: "UserDragEnded",
                    move_only: moveOnly,
                    gesture_id: grab,
                    internal_id: id,
                    final_rect: root.roundRect(win.frameGeometry)
                });
                grab = 0;
            }
        });

        if (emitCreated) {
            root.pinWindowToDesktop0(win);
            root.queueEvent({ type: "WindowCreated", window: root.snapshotWindow(win) });
            if (!win.deleted && KWin.Workspace.activeWindow === win) {
                root.queueEvent({ type: "WindowFocused", internal_id: id });
            }
        }
    }

    function pinWindowToDesktop0(win) {
        if (!root.wmActive || !win || win.deleted || win.onAllDesktops) {
            return;
        }
        const desktops = KWin.Workspace.desktops;
        if (desktops && desktops.length > 0) {
            win.desktops = [desktops[0]];
        }
    }

    function flagsMatch(win, saved) {
        return win.skipTaskbar === saved.skipTaskbar && win.skipSwitcher === saved.skipSwitcher
            && win.skipPager === saved.skipPager;
    }

    function verifiedRelease(id, registration, win) {
        const saved = registration.released;
        return saved && saved.epoch === root.daemonEpoch && registration.live
            && !registration.repair && !registration.releasing && !root.hiddenSavedFlags[id]
            && win && !win.deleted && !win.minimized && root.flagsMatch(win, saved)
            ? saved.hideGen : undefined;
    }

    function recoveryFence() {
        // Teardown starts with live=false. A pass already underway must
        // stop if a setter causes teardown or a new handshake.
        const script = root.lifetime;
        const live = script.live;
        const floor = root.snapshotFloor;
        const epoch = root.daemonEpoch;
        // A pending snapshot can connect without changing floor or epoch.
        // Remember that transition even if the connection fails again.
        const connection = root.connectionToken;
        const disconnected = live && !root.connected;
        return () => script.live === live && root.lifetime === script
            && connection === root.connectionToken && (!disconnected || !root.connected)
            && floor === root.snapshotFloor && epoch === root.daemonEpoch;
    }

    function releaseHide(win, id, retainOwnership, guard) {
        const sameSession = root.recoveryFence();
        const registration = root.windowSignals[id];
        const saved = root.hiddenSavedFlags[id] || (registration && registration.repair);
        const generation = registration && registration.txGen;
        const attempt = registration && registration.attempt;
        if (!saved || !win || root.trackedWindows[id] !== win || win.deleted) {
            return false;
        }
        // A nested hide must inherit the original user flags, not a mix
        // sampled halfway through this release. Give it a distinct token.
        if (!retainOwnership) {
            if (registration) {
                registration.releasing = saved;
                registration.repair = saved;
            }
            delete root.hiddenSavedFlags[id];
        }
        // Only retained ownership can be reused by a newer hide. A newer
        // show by itself must not interrupt release of the remaining flags.
        const current = () => sameSession() && root.windowSignals[id] === registration
            && (!registration || (registration.live
                && (!retainOwnership || (registration.txGen === generation && registration.attempt === attempt))))
            && root.trackedWindows[id] === win && !win.deleted
            && root.hiddenSavedFlags[id] === (retainOwnership ? saved : undefined)
            && (!guard || (guard() && !win.minimized));
        try {
            if (!current()) return false;
            if (win.skipTaskbar !== saved.skipTaskbar) win.skipTaskbar = saved.skipTaskbar;
            if (!current()) return false;
            if (win.skipSwitcher !== saved.skipSwitcher) win.skipSwitcher = saved.skipSwitcher;
            if (!current()) return false;
            if (win.skipPager !== saved.skipPager) win.skipPager = saved.skipPager;
            if (!current() || !root.flagsMatch(win, saved)) return false;
            if (registration && !retainOwnership && registration.repair === saved) {
                registration.repair = null;
                registration.released = saved;
            }
            return true;
        } catch (err) {
            console.warn("AeroGrid flag restore failed", id, err);
            return false;
        } finally {
            if (registration && registration.releasing === saved) registration.releasing = null;
        }
    }

    function restoreOwned(win, id, guard) {
        // An external unminimize may precede delivery of its notification.
        const sameSession = root.recoveryFence();
        const registration = root.windowSignals[id];
        const generation = registration && registration.txGen;
        const attempt = registration && registration.attempt;
        const saved = root.hiddenSavedFlags[id];
        const owns = () => sameSession()
            && (!registration || (registration.live && registration.txGen === generation
                    && registration.attempt === attempt))
            && root.windowSignals[id] === registration && root.trackedWindows[id] === win
            && saved && root.hiddenSavedFlags[id] === saved && (!guard || guard());
        if (registration && registration.observeMinimized) {
            registration.observeMinimized();
        }
        if (!owns()) {
            return false;
        }
        try {
            if (win.minimized) {
                root.setOwnedMinimized(win, id, false);
            }
        } catch (err) {
            if (guard) throw err;
            console.warn("AeroGrid unminimize failed", id, err);
        }
        if (!owns()) return false;
        if (win.deleted || win.minimized) {
            if (!root.lifetime.live) {
                // No later retry after destruction. Keep manual restore accessible.
                root.releaseHide(win, id);
            }
            return false;
        }
        if (!guard) return root.releaseHide(win, id);
        // Keep the original flags recoverable across interruption. A nested
        // show or RestoreAll can finish the release under its own authority.
        if (!root.releaseHide(win, id, true, guard) || !owns()) {
            // A delayed user minimize during a skip setter must relinquish
            // ownership before a snapshot or recovery sees a bridge hide.
            if (owns() && win.minimized && !registration.minimized) registration.observeMinimized();
            if (owns() && !win.minimized) {
                // A refused skip setter leaves repair work, not minimize ownership.
                registration.repair = saved;
                delete root.hiddenSavedFlags[id];
            }
            return false;
        }
        delete root.hiddenSavedFlags[id];
        registration.released = saved;
        return true;
    }

    function pendingRepairs() {
        return Object.keys(root.windowSignals).filter(id => root.windowSignals[id].repair);
    }

    function outstandingRestores() {
        return Object.keys(root.hiddenSavedFlags).length + root.pendingRepairs().length;
    }

    function retryFlagRepairs() {
        const sameSession = root.recoveryFence();
        for (const id of root.pendingRepairs()) {
            if (!sameSession()) break;
            const registration = root.windowSignals[id];
            if (registration && !registration.releasing && !root.hiddenSavedFlags[id]) {
                root.releaseHide(root.trackedWindows[id], id);
            }
        }
    }

    function restoreAllHiddenSync() {
        // Includes the disconnect watchdog and script teardown.
        const sameSession = root.recoveryFence();
        root.focusFence++;
        // Snapshot actual ownership, not just IDs. An earlier setter can
        // replace another client or issue a newer hide with the same flags.
        const pending = Object.keys(root.hiddenSavedFlags).map(id => {
            const win = root.trackedWindows[id];
            const registration = root.windowSignals[id];
            const generation = registration && registration.txGen;
            const attempt = registration && registration.attempt;
            const saved = root.hiddenSavedFlags[id];
            const current = () => sameSession() && root.windowSignals[id] === registration
                && (!registration || (registration.live && registration.txGen === generation
                    && registration.attempt === attempt))
                && root.hiddenSavedFlags[id] === saved && root.trackedWindows[id] === win
                && win && !win.deleted;
            return { id: id, win: win, current: current };
        });
        root.retryFlagRepairs();
        let restored = 0;
        for (const entry of pending) {
            if (!entry.current()) continue;
            if (root.restoreOwned(entry.win, entry.id)) {
                restored++;
            } else if (entry.current()) {
                // A live refusal needs manual access AND retry evidence.
                root.releaseHide(entry.win, entry.id, true);
            }
        }
        return restored;
    }

    function startKGlobalAccelCleanup() {
        if (!root.lifetime.live || root.connected || root.cleanupSuperseded) return;
        if (root.cleanupRun) {
            // A watchdog for a later disconnect may arrive before the old reply.
            if (!root.cleanupRun.current()) root.cleanupWanted = true;
            return;
        }
        const script = root.lifetime;
        const connection = root.connectionToken;
        const epoch = root.daemonEpoch;
        // Unlike recoveryFence(), a failed snapshot does not retire orphan cleanup.
        const current = () => script.live && root.lifetime === script && !root.connected
            && !root.cleanupSuperseded && root.connectionToken === connection && root.daemonEpoch === epoch;
        root.cleanupRun = {current, pending: false, step: "component", groups: {}, owners: [],
            names: []};
        root.pumpCleanup();
    }

    function cleanupReply(args) {
        if (!root.lifetime.live) return;
        const run = root.cleanupRun;
        if (!run || !run.pending) return;
        run.pending = false;
        if (!run.current()) {
            root.pumpCleanup();
            return;
        }
        const value = args && args.length === 1 ? args[0] : undefined;
        if (run.step === "component") {
            if (typeof value === "string" && value.startsWith("/component/")) {
                run.path = value;
                run.step = "names";
            } else {
                run.step = "done";
            }
        } else if (run.step === "names") {
            if (value && typeof value !== "string" && Number.isInteger(value.length)) {
                for (let i = 0; i < value.length; i++) {
                    const name = value[i];
                    if (typeof name !== "string") continue;
                    // Quoted TOML mode keys may be empty or include line separators.
                    const match = /^_k_session:[0-9a-fA-F]{32}(:[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)+):mode-[\s\S]*-id-\d+$/.exec(name);
                    if (!match || match[1].length > 255) continue;
                    const owner = match[1];
                    if (!run.groups[owner]) {
                        run.groups[owner] = [];
                        run.owners.push(owner);
                    }
                    run.groups[owner].push(name);
                }
            }
            run.step = "next";
        } else if (run.step === "owner") {
            // Only a dead unique bus name stays dead across a delayed unregister.
            if (value === false) run.names = run.groups[run.owner];
            run.step = "next";
        } else if (run.step === "unregister") {
            run.step = "next";
        }
        root.pumpCleanup();
    }

    function pumpCleanup() {
        const run = root.cleanupRun;
        // Never recycle a DBusCall until its own success/failure callback drains.
        if (!run || run.pending || !root.lifetime.live) return;
        const current = run.current();
        if (!current || run.step === "done" ||
                (run.step === "next" && !run.names.length && !run.owners.length)) {
            root.cleanupRun = null;
            if (root.cleanupWanted) {
                root.cleanupWanted = false;
                root.startKGlobalAccelCleanup();
            } else if (current) {
                // Even an empty pass may precede a lost reply and a later crash.
                cleanupRetryTimer.restart();
            }
            return;
        }
        if (root.pollInFlight) return;
        run.pending = true;
        if (run.step === "component") {
            cleanupGetCompCall.arguments = ["aerogrid"];
            cleanupGetCompCall.call();
        } else if (run.step === "names") {
            cleanupNamesCall.path = run.path;
            cleanupNamesCall.arguments = ["default"];
            cleanupNamesCall.call();
        } else if (run.names.length) {
            run.step = "unregister";
            cleanupUnregCall.arguments = ["aerogrid", run.names.shift()];
            cleanupUnregCall.call();
        } else {
            run.step = "owner";
            run.owner = run.owners.shift();
            cleanupOwnerCall.arguments = [run.owner];
            cleanupOwnerCall.call();
        }
    }

    function ackModalOverlayFocus() {
        const session = root.modalSession;
        if (!session || session.captured || !modalOverlay.visible || !modalOverlay.active ||
                !modalKeys.activeFocus || !root.lifetime.live) return;
        session.captured = true;
        modalFocusTimer.stop();
        const tok = root.pendingModalToken;
        root.pendingModalToken = 0;
        if (tok) root.queueEvent({ type: "ModalAck", token: tok, ok: true });
    }

    function dismissModalOverlay() {
        if (!root.modalSession) return;
        // A replay has no pending RPC. Loss of its grab must also restore main.
        const needsExit = !root.pendingModalToken;
        const sameSession = root.recoveryFence();
        root.closeModalOverlay();
        if (needsExit && sameSession() && !root.modalSession) {
            root.queueEvent({ type: "TrayAction", action: "ExitModeToMain" });
        }
    }

    function positionModalOverlay() {
        let geom = null;
        try {
            const activeScreen = KWin.Workspace.activeScreen;
            if (activeScreen && activeScreen.geometry) {
                geom = activeScreen.geometry;
            }
        } catch (_err) {
            geom = null;
        }
        if (!geom) {
            const screens = KWin.Workspace.screens || [];
            if (screens.length > 0 && screens[0] && screens[0].geometry) {
                geom = screens[0].geometry;
            }
        }
        if (geom) {
            modalOverlay.x = Math.round(geom.x + (geom.width - modalOverlay.width) / 2);
            modalOverlay.y = Math.round(geom.y + 36);
        } else {
            modalOverlay.x = 0;
            modalOverlay.y = 0;
        }
    }

    function openModalOverlay(token, bindings) {
        const active = KWin.Workspace.activeWindow;
        root.modalGeneration++;
        const session = { captured: false };
        root.modalSession = session;
        root.preModalWindow = root.isInternalOverlay(active) ? null : active;
        root.modalBindings = Array.isArray(bindings) ? bindings : [];
        root.pendingModalToken = token;
        root.positionModalOverlay();
        modalFocusTimer.restart();
        modalOverlay.visible = true;
        if (root.modalSession === session) root.ackModalOverlayFocus();
    }

    function closeModalOverlay() {
        const sameSession = root.recoveryFence();
        // Hiding synchronously emits focus and visibility signals.
        root.modalSession = null;
        const generation = root.modalGeneration;
        const prev = root.preModalWindow;
        root.preModalWindow = null;
        root.modalBindings = [];
        modalFocusTimer.stop();
        // Never leak `pendingModalToken` if closed before focus arrives (`R1-M4`).
        if (root.pendingModalToken) {
            const tok = root.pendingModalToken;
            root.pendingModalToken = 0;
            root.queueEvent({
                type: "ModalAck",
                token: tok,
                ok: false,
                error: "KDE modal overlay closed before acquiring focus"
            });
        }
        if (!sameSession()) return;
        modalOverlay.visible = false;
        if (prev && sameSession() && root.lifetime.live && !modalOverlay.visible) {
            Qt.callLater(() => {
                if (sameSession() && generation === root.modalGeneration && !modalOverlay.visible &&
                        !KWin.Workspace.activeWindow && !prev.deleted && !prev.minimized) {
                    KWin.Workspace.activeWindow = prev;
                }
            });
        }
    }

    function pollFailed() {
        root.pollInFlight = false;
        root.connected = false;
        if (root.modalSession) root.closeModalOverlay();
        if (!disconnectRestoreTimer.running && !(root.recoveryAttempts >= 3)) {
            disconnectRestoreTimer.start();
        }
        reconnectTimer.start();
        if (root.cleanupRun) root.pumpCleanup();
    }

    function startPoll() {
        if (root.pollInFlight) {
            return;
        }
        root.pollInFlight = true;
        const req = {
            bridge_id: root.bridgeId,
            daemon_epoch: root.daemonEpoch,
            last_ack_seq: root.lastAckSeq
        };
        if (!root.connected || root.reconcilePending) {
            // The existing poll cycle owns recovery. Do not let a newer
            // push race ahead of the snapshot and invalidate its floor.
            root.connected = false;
            root.reconcilePending = false;
            // Reserve a unique fence, even for consecutive snapshots. Any
            // outstanding push still owns its D-Bus slot until its callback.
            root.snapshotFloor = ++root.batchSerial;
            root.latestFocusGen = 0;
            req.batch_floor = root.snapshotFloor;
            // Old modal bindings and pending callbacks belong to the old
            // command stream, even before we learn the new daemon's epoch.
            root.pendingModalToken = 0;
            root.preModalWindow = null;
            root.closeModalOverlay();
            root.inFlightBatch = "";
            root.inFlightGrabRisk = false;
            root.pushFailCount = 0;
            root.pendingEvents = [];
            req.monitors = root.snapshotMonitors();
            const wins = [];
            const ids = Object.keys(root.trackedWindows);
            for (let i = 0; i < ids.length; i++) {
                const w = root.trackedWindows[ids[i]];
                if (w && !w.deleted && !w.internalWindow && !w.dock) {
                    root.windowSignals[ids[i]].txGen = 0;
                    root.windowSignals[ids[i]].pulsing = false;
                    wins.push(root.snapshotWindow(w));
                }
            }
            req.windows = wins;
        }
        pollCall.arguments = [JSON.stringify(req)];
        pollCall.call();
    }

    function affectsGrab(ev) {
        return ev.type === "UserDragStarted" || ev.type === "UserDragEnded" ||
            ev.type === "WindowDestroyed" || ev.type === "ModalAck" ||
            ev.type === "HotkeyTriggered" ||
            (ev.type === "TrayAction" && ev.action === "ExitModeToMain");
    }

    function queueEvent(ev) {
        if (root.reconcilePending) {
            return;
        }
        if (root.pendingEvents.length >= 2048) {
            if (root.affectsGrab(root.pendingEvents.shift())) {
                root.reconcilePending = true;
                return;
            }
        }
        root.pendingEvents.push(ev);
        if (!eventBatchTimer.running) {
            eventBatchTimer.start();
        }
    }

    function flushEvents() {
        if (!root.connected || root.reconcilePending || root.daemonEpoch === 0 ||
                root.pushInFlight || (!root.inFlightBatch && root.pendingEvents.length === 0)) {
            return;
        }
        if (!root.inFlightBatch) {
            const events = root.pendingEvents.splice(0, 256);
            root.inFlightGrabRisk = events.some(root.affectsGrab);
            root.inFlightBatch = JSON.stringify({
                bridge_id: root.bridgeId,
                daemon_epoch: root.daemonEpoch,
                batch_seq: ++root.batchSerial,
                events: events
            });
        }
        root.pushInFlight = true;
        pushCall.arguments = [root.inFlightBatch];
        pushCall.call();
    }

    function sendFullSnapshot() {
        root.focusFence++;
        const wins = [];
        const ids = Object.keys(root.trackedWindows);
        for (let i = 0; i < ids.length; i++) {
            const w = root.trackedWindows[ids[i]];
            if (w && !w.deleted && !w.internalWindow && !w.dock) {
                wins.push(root.snapshotWindow(w));
            }
        }
        root.queueEvent({
            type: "FullSnapshot",
            monitors: root.snapshotMonitors(),
            windows: wins
        });
    }

    function handlePollEnvelope(env) {
        // Superseded poll response carries no commands and must not touch `lastAckSeq` (`R1-C4`).
        if (env.superseded) {
            return;
        }
        if (typeof env.daemon_epoch === "number") {
            const epochChanged = root.daemonEpoch !== 0 && env.daemon_epoch !== root.daemonEpoch;
            root.daemonEpoch = env.daemon_epoch;
            if (epochChanged) {
                // Snapshot capture already fenced the old queue. Preserve
                // events observed since then, including newly mapped windows.
                // Unsent command receipts must not acquire the new epoch
                // when flushEvents serializes them.
                root.pendingEvents = root.pendingEvents.filter(ev =>
                    ev.type !== "RestoreSummary" && ev.type !== "FrameApplied"
                    && ev.type !== "WindowHidden" && ev.type !== "WindowGone"
                    && ev.type !== "FocusApplied");
                root.inFlightBatch = "";
                root.inFlightGrabRisk = false;
                root.pushFailCount = 0;
                root.lastAckSeq = 0;
            }
        }
        if (typeof env.seq === "number" && env.seq > root.lastAckSeq) {
            root.lastAckSeq = env.seq;
        }
        // An epoch change requires a snapshot poll at the server. Sending
        // another snapshot here would cancel grabs begun after capture.
        if (env.resync_required) {
            root.sendFullSnapshot();
        }
        const script = root.lifetime;
        const floor = root.snapshotFloor;
        const epoch = root.daemonEpoch;
        const cmds = Array.isArray(env.commands) ? env.commands : [];
        for (let i = 0; i < cmds.length; i++) {
            root.executeCommand(cmds[i]);
            if (!script.live || floor !== root.snapshotFloor || epoch !== root.daemonEpoch) return;
        }
        if (root.pendingEvents.length > 0) {
            root.flushEvents();
        }
    }

    function outputForFrame(rect) {
        // screenAt can return the nearest output even in a gap. Require
        // independent, unique half-open containment in live logical geometry.
        const valid = r => r && Number.isFinite(r.x) && Number.isFinite(r.y)
            && Number.isFinite(r.width) && Number.isFinite(r.height) && r.width > 0 && r.height > 0;
        if (!valid(rect)) return null;
        const x = rect.x + rect.width / 2;
        const y = rect.y + rect.height / 2;
        if (!Number.isFinite(x) || !Number.isFinite(y)) return null;
        try {
            const screens = KWin.Workspace.screens;
            let hit = null;
            for (const screen of screens) {
                const g = screen && screen.geometry;
                if (!valid(g)) return null;
                if (g.x <= x && x < g.x + g.width && g.y <= y && y < g.y + g.height) {
                    if (hit) return null;
                    hit = screen;
                }
            }
            return hit && KWin.Workspace.screenAt(Qt.point(x, y)) === hit ? hit : null;
        } catch (_) {
            return null;
        }
    }

    function crossOutputStage(frame, target) {
        // KWin can wait for a resize commit while GTK waits for a frame on
        // the idle destination (#242). Move there at the exact old size first.
        // Even a delayed provisional readback must exceed the tracker's
        // largest tolerance (2 logical pixels + up to 16 for XWayland).
        if ((frame.x === target.x && frame.y === target.y)
                || Math.max(Math.abs(Math.round(frame.width) - Math.round(target.width)),
                            Math.abs(Math.round(frame.height) - Math.round(target.height))) <= 18) {
            return null;
        }
        const source = root.outputForFrame(frame);
        const destination = root.outputForFrame(target);
        if (!source || !destination || source === destination) return null;
        const rect = Qt.rect(target.x + (target.width - frame.width) / 2,
                             target.y + (target.height - frame.height) / 2,
                             frame.width, frame.height);
        if ((rect.x === frame.x && rect.y === frame.y)
                || root.outputForFrame(rect) !== destination) return null;
        return { source, destination, rect };
    }

    function damagePulse(frame, target) {
        // #258: leave the center on the source. KWin damages both bounds on
        // each move, so the idle destination can deliver GTK's frame callback
        // even after we return to the exact source before requesting a resize.
        if (![frame.x, frame.y, frame.width, frame.height].every(Number.isInteger)
                || frame.width < 128 || (frame.width === target.width && frame.height === target.height)
                || Math.max(Math.abs(frame.width - target.width),
                            Math.abs(frame.height - target.height)) > 18) return null;
        const source = root.outputForFrame(frame);
        const destination = root.outputForFrame(target);
        if (!source || !destination || source === destination
                || source.devicePixelRatio !== 1 || destination.devicePixelRatio !== 1) return null;
        const s = source.geometry;
        const d = destination.geometry;
        const inside = (r, g) => r.x >= g.x && r.y >= g.y
            && r.x + r.width <= g.x + g.width && r.y + r.height <= g.y + g.height;
        if (s.y !== d.y || s.width !== d.width || s.height !== d.height
                || Math.abs(s.x - d.x) !== s.width
                || !inside(frame, s) || !inside(target, d)) return null;
        const x = d.x > s.x ? d.x - frame.width + 32 : s.x - 32;
        const rect = Qt.rect(x, frame.y, frame.width, frame.height);
        if (Math.abs(frame.x - target.x) <= 18 || Math.abs(x - target.x) <= 18
                || root.outputForFrame(rect) !== source) return null;
        return { source, destination, rect };
    }

    function applyShowMove(op, captured, batchLive) {
        const id = op.internal_id;
        const { win, registration, previous } = captured;
        if (root.trackedWindows[id] !== win || root.windowSignals[id] !== registration) return;
        if (!win || win.deleted) {
            root.queueEvent({ type: "WindowGone", internal_id: id, tx_gen: op.tx_gen });
            return;
        }
        const saved = root.hiddenSavedFlags[id];
        if (!registration || !registration.live || previous > op.tx_gen
                || registration.txGen !== previous || registration.attempt !== captured.attempt
                || (saved && saved !== captured.saved)) return;

        // A disabled reconnect can request proof for an already visible client.
        if (!root.wmActive && !op.unhide) return;
        const position = root.wmActive || Boolean(saved);
        const move = position && !op.is_native_fullscreen && win.moveable;
        const resize = move && win.resizeable;
        if (!batchLive() || (move && (win.fullScreen || win.move || win.resize)
                && !(op.unhide && (saved || registration.repair)))) return;
        // Only accepted operations supersede the caller, even on same-gen replay.
        const attempt = {};
        registration.attempt = attempt;
        const live = generation => batchLive() && registration.live
            && registration.attempt === attempt && registration.txGen === generation
            && root.windowSignals[id] === registration && root.trackedWindows[id] === win
            && !win.deleted;
        const authorized = generation => live(generation) && !root.hiddenSavedFlags[id]
            && !registration.repair && !registration.releasing
            && (!move || (win.moveable && !win.fullScreen && !win.move && !win.resize))
            && (!resize || win.resizeable);
        const current = generation => {
            if (!live(generation) || root.hiddenSavedFlags[id]) return false;
            if (!win.minimized) return authorized(generation);
            // Publish even a delayed user minimize before a restore can coalesce it.
            registration.observeMinimized();
            return false;
        };
        if (!live(previous)) return;
        if (saved) {
            root.restoreOwned(win, id, () => live(previous));
        } else if (registration.releasing) {
            // The outer repair owns the remaining writes. Record supersession
            // without positioning or certifying a partly repaired window.
            registration.txGen = op.tx_gen;
            return;
        } else if (registration.repair) {
            root.releaseHide(win, id);
        }
        if (!current(previous)) return;
        if (position) root.pinWindowToDesktop0(win);
        if (!current(previous)) return;
        if (resize) {
            if (win.tile) {
                if (typeof win.tile.unmanage === "function") {
                    win.tile.unmanage(win);
                } else {
                    win.tile = null;
                }
            }
            if (!current(previous)) return;
            win.setMaximize(false, false);
            if (!current(previous)) return;
        }
        if (move) {
            const r = op.target_rect;
            const old = win.frameGeometry;
            const frame = Qt.rect(old.x, old.y, old.width, old.height);
            const size = resize ? r : frame;
            // KWin can discard the move along with a below-minimum resize (#351).
            const minimum = resize && win.minSize;
            const width = Math.round(size.width);
            const minWidth = minimum && Number.isFinite(minimum.width) && minimum.width > 0
                ? Math.ceil(minimum.width) : 1;
            const rawTarget = Qt.rect(Math.round(r.x), Math.round(r.y),
                                      Math.max(minWidth, width), Math.round(size.height));
            const target = Qt.rect(rawTarget.x, rawTarget.y,
                                   rawTarget.width, Math.max(1, rawTarget.height));
            // Settlement compares the original offer, even if a retry lost
            // resize permission and the actuator can only move the window.
            const distance = observed => Math.max(Math.abs(observed.x - target.x),
                Math.abs(observed.y - target.y),
                Math.abs(observed.width - Math.max(1, Math.round(r.width))),
                Math.abs(observed.height - Math.max(1, Math.round(r.height))));
            // A provisional frame must also be outside the original offer's tolerance.
            const canPrepare = resize && Number.isFinite(width) && width > 0;
            const stage = canPrepare && Math.max(Math.abs(Math.round(frame.width) - width),
                Math.abs(Math.round(frame.height) - rawTarget.height)) > 18
                && root.crossOutputStage(frame, rawTarget);
            const pulse = !stage && canPrepare && !saved && op.unhide === false
                && op.is_floating === false && op.tx_gen > 0
                && KWin.Workspace.activeWindow && KWin.Workspace.activeWindow !== win
                && root.damagePulse(frame, rawTarget);
            if (!current(previous)) return;
            registration.txGen = op.tx_gen;
            const preliminary = rect => {
                const marker = { attempt, rect,
                    current: () => authorized(op.tx_gen) && !win.minimized };
                registration.stage = marker;
                try {
                    win.frameGeometry = rect;
                } finally {
                    if (registration.stage === marker) registration.stage = null;
                }
            };
            if (pulse) {
                const grab = registration.lastGrab;
                registration.pulsing = true;
                for (const rect of [pulse.rect, frame]) {
                    preliminary(rect);
                    if (!current(op.tx_gen) || registration.lastGrab !== grab) return;
                    const livePulse = root.damagePulse(frame, rawTarget);
                    if (!livePulse || livePulse.source !== pulse.source
                            || livePulse.destination !== pulse.destination
                            || livePulse.rect.x !== pulse.rect.x
                            || !current(op.tx_gen) || registration.lastGrab !== grab) return;
                    const actual = win.frameGeometry;
                    if (actual.x !== rect.x || actual.y !== rect.y
                            || actual.width !== rect.width || actual.height !== rect.height) {
                        const observed = root.roundRect(actual);
                        if (distance(observed) > 18 && current(op.tx_gen))
                            root.queueEvent({ type: "WindowGeometryObserved", internal_id: id,
                                tx_gen: op.tx_gen, rect: observed, left_mouse_down: false });
                        return;
                    }
                }
            } else if (stage) {
                preliminary(stage.rect);
                if (!current(op.tx_gen) || root.outputForFrame(frame) !== stage.source
                        || root.outputForFrame(stage.rect) !== stage.destination
                        || root.outputForFrame(target) !== stage.destination
                        || !current(op.tx_gen)) return;
            }
            // A refused preliminary write may have snapped close enough to
            // settle a replay before its client commits. Do not credit it.
            registration.pulsing = registration.pulsing && !op.unhide
                && distance(frame) > 0 && distance(root.roundRect(frame)) <= 18 ? frame : false;
            win.frameGeometry = target;
        } else {
            registration.txGen = op.tx_gen;
        }
        if (!current(op.tx_gen)) return;
        if (registration.pulsing && !op.unhide
                && root.pulsePending(registration, win.frameGeometry)) return;
        const observed = root.roundRect(win.frameGeometry);
        const released = root.verifiedRelease(id, registration, win);
        if (current(op.tx_gen)) {
            root.queueEvent({ type: "FrameApplied", internal_id: id,
                              tx_gen: op.tx_gen, restored_hide: released, observed_rect: observed });
        }
    }

    function executeCommand(cmd) {
        switch (cmd.type) {
            case "ShowAndMove": {
                const script = root.lifetime;
                const floor = root.snapshotFloor;
                const epoch = root.daemonEpoch;
                const active = root.wmActive;
                const fence = root.focusFence;
                const batchLive = () => script.live && root.lifetime === script
                    && floor === root.snapshotFloor && fence === root.focusFence
                    && epoch === root.daemonEpoch && active === root.wmActive;
                const ops = Array.isArray(cmd.ops) ? cmd.ops : [];
                // A setter on an earlier client can supersede a later sibling.
                const targets = ops.map(op => {
                    const registration = root.windowSignals[op.internal_id];
                    return {
                        registration,
                        win: root.trackedWindows[op.internal_id],
                        attempt: registration && registration.attempt,
                        previous: registration && registration.txGen,
                        saved: root.hiddenSavedFlags[op.internal_id]
                    };
                });
                for (let i = 0; i < ops.length; i++) {
                    if (!batchLive()) break;
                    try {
                        root.applyShowMove(ops[i], targets[i], batchLive);
                    } catch (err) {
                        console.warn("AeroGrid frame write failed", ops[i].internal_id, err);
                    }
                }
                break;
            }
            case "HideAndFocus": {
                // Capture before even the first hide: its signals can retire
                // the target, fence this snapshot or issue a newer command.
                const focus = cmd.focus;
                const focusFloor = root.snapshotFloor;
                const epoch = root.daemonEpoch;
                const fence = root.focusFence;
                const script = root.lifetime;
                const targetId = focus && focus.internal_id;
                const target = targetId === null ? null : root.trackedWindows[targetId];
                const listener = root.windowSignals[targetId];
                const newest = focus && focus.focus_gen > root.latestFocusGen;
                if (newest) {
                    root.latestFocusGen = focus.focus_gen;
                }
                const hides = Array.isArray(cmd.hides) ? cmd.hides : [];
                const batchLive = () => script.live && root.lifetime === script
                    && focusFloor === root.snapshotFloor && epoch === root.daemonEpoch
                    && fence === root.focusFence && root.wmActive;
                const targets = hides.map(h => {
                    const registration = root.windowSignals[h.internal_id];
                    return { registration, attempt: registration && registration.attempt };
                });
                for (let i = 0; i < hides.length; i++) {
                    if (!batchLive()) break;
                    const h = hides[i];
                    const win = root.trackedWindows[h.internal_id];
                    if (!win || win.deleted) {
                        root.queueEvent({
                            type: "WindowGone",
                            internal_id: h.internal_id,
                            tx_gen: h.tx_gen
                        });
                        continue;
                    }
                    const registration = targets[i].registration;
                    if (!registration || !registration.live || registration.txGen > h.tx_gen
                            || registration.attempt !== targets[i].attempt
                            || root.windowSignals[h.internal_id] !== registration) continue;
                    // Even a native minimize supersedes the previous move.
                    const attempt = {};
                    registration.attempt = attempt;
                    registration.txGen = h.tx_gen;
                    if (root.hiddenSavedFlags[h.internal_id] && !win.minimized && registration.minimized) {
                        // An external restore raced a repeated hide.
                        registration.observeMinimized();
                        continue;
                    }
                    if (!root.hiddenSavedFlags[h.internal_id]) {
                        if (win.minimized) {
                            // A native minimize won the race with this hide.
                            root.queueEvent({
                                type: "WindowStateChanged",
                                internal_id: h.internal_id,
                                is_minimized: true
                            });
                            continue;
                        }
                        // Establish the visible baseline before publishing
                        // provisional ownership for the skip writes.
                        registration.observeMinimized();
                        const flags = registration.releasing || registration.repair || win;
                        registration.repair = null;
                        registration.released = null;
                        root.hiddenSavedFlags[h.internal_id] = {
                            skipTaskbar: Boolean(flags.skipTaskbar),
                            skipSwitcher: Boolean(flags.skipSwitcher),
                            skipPager: Boolean(flags.skipPager)
                        };
                    }
                    const saved = root.hiddenSavedFlags[h.internal_id];
                    // Native setters may synchronously release or replace the hide.
                    // The final minimized bit alone cannot prove ownership.
                    const ownsHide = () => batchLive() && registration.live
                        && root.windowSignals[h.internal_id] === registration
                        && root.trackedWindows[h.internal_id] === win
                        && registration.attempt === attempt
                        && registration.txGen === h.tx_gen
                        && root.hiddenSavedFlags[h.internal_id] === saved
                        && !win.deleted;
                    win.skipTaskbar = true;
                    if (!ownsHide()) continue;
                    win.skipSwitcher = true;
                    if (!ownsHide()) continue;
                    win.skipPager = true;
                    if (!ownsHide()) continue;
                    // No bridge minimize has run yet. A native edge during
                    // the skip setters is external even if its signal is late.
                    registration.observeMinimized();
                    if (!ownsHide()) continue;
                    if (!win.minimized) {
                        try {
                            root.setOwnedMinimized(win, h.internal_id, true);
                        } finally {
                            if (ownsHide() && !win.minimized) {
                                root.releaseHide(win, h.internal_id);
                            }
                        }
                        if (!ownsHide() || !win.minimized) {
                            continue;
                        }
                    }
                    saved.hideGen = h.tx_gen;
                    saved.epoch = epoch;
                    root.queueEvent({
                        type: "WindowHidden",
                        internal_id: h.internal_id,
                        tx_gen: h.tx_gen
                    });
                }
                if (newest) {
                    const current = () => script.live && focusFloor === root.snapshotFloor
                        && epoch === root.daemonEpoch
                        && fence === root.focusFence && root.wmActive
                        && focus.focus_gen === root.latestFocusGen
                        && (targetId === null || (listener && listener.live && target
                            && !target.deleted && !target.minimized));
                    // Defer focus transfer via `Qt.callLater()` so KWin's post-minimize focus pass
                    // NEVER clobbers our target window (`TDD.md §8.3`, `R1-H3`).
                    Qt.callLater(() => {
                        if (!current()) {
                            return;
                        }
                        if (target) {
                            KWin.Workspace.activeWindow = target;
                        }
                        if (!current() || KWin.Workspace.activeWindow !== target) {
                            return;
                        }
                        root.queueEvent({
                            type: "FocusApplied",
                            focus_gen: focus.focus_gen,
                            internal_id: targetId
                        });
                    });
                }
                break;
            }
            case "CloseWindow": {
                const win = root.trackedWindows[cmd.internal_id];
                if (!win || win.deleted) {
                    root.queueEvent({
                        type: "CloseResult",
                        token: cmd.token,
                        closed: false,
                        error: "window not found"
                    });
                } else {
                    win.closeWindow();
                    root.queueEvent({ type: "CloseResult", token: cmd.token, closed: true });
                }
                break;
            }
            case "FetchTitles": {
                const ids = Array.isArray(cmd.internal_ids) ? cmd.internal_ids : [];
                const entries = [];
                for (let i = 0; i < ids.length; i++) {
                    const w = root.trackedWindows[ids[i]];
                    entries.push({
                        internal_id: ids[i],
                        title: w && !w.deleted ? String(w.caption || "") : null
                    });
                }
                root.queueEvent({ type: "TitlesResult", token: cmd.token, entries: entries });
                break;
            }
            case "DumpDebugInfo": {
                const w = root.trackedWindows[cmd.internal_id];
                if (!w || w.deleted) {
                    root.queueEvent({
                        type: "DebugInfoResult",
                        token: cmd.token,
                        info: null,
                        error: "window not found"
                    });
                } else {
                    root.queueEvent({
                        type: "DebugInfoResult",
                        token: cmd.token,
                        info: JSON.stringify(root.snapshotWindow(w), null, 2)
                    });
                }
                break;
            }
            case "SetNativeWindowState": {
                const w = root.trackedWindows[cmd.internal_id];
                if (!w || w.deleted) {
                    root.queueEvent({
                        type: "NativeWindowStateResult",
                        token: cmd.token,
                        changed: false,
                        active: false,
                        error: "window not found"
                    });
                } else if (cmd.op === "minimize") {
                    const wasMin = Boolean(w.minimized);
                    if (!wasMin) {
                        w.minimized = true;
                    }
                    root.queueEvent({
                        type: "NativeWindowStateResult",
                        token: cmd.token,
                        changed: !wasMin,
                        active: true
                    });
                } else {
                    const wasFs = Boolean(w.fullScreen);
                    const wantFs = cmd.fullscreen === null || cmd.fullscreen === undefined
                        ? !wasFs
                        : Boolean(cmd.fullscreen);
                    w.fullScreen = wantFs;
                    root.queueEvent({
                        type: "NativeWindowStateResult",
                        token: cmd.token,
                        changed: wantFs !== wasFs,
                        active: wantFs
                    });
                }
                break;
            }
            case "UpdateRuntimeConfig": {
                if (!cmd.wm_active) {
                    root.focusFence++;
                }
                root.wmActive = Boolean(cmd.wm_active);
                root.modalOverlayEnabled = Boolean(cmd.kde_modal_overlay);
                if (!root.modalOverlayEnabled && modalOverlay.visible) {
                    root.closeModalOverlay();
                }
                break;
            }
            case "EnterModalOverlay": {
                if (root.modalOverlayEnabled) {
                    root.openModalOverlay(cmd.token, cmd.bindings || []);
                } else {
                    root.queueEvent({
                        type: "ModalAck",
                        token: cmd.token,
                        ok: false,
                        error: "KDE modal overlay is disabled in config"
                    });
                }
                break;
            }
            case "ExitModalOverlay": {
                root.closeModalOverlay();
                break;
            }
            case "RequestFullRefresh": {
                root.sendFullSnapshot();
                break;
            }
            case "ActivateWindow": {
                const pid = Number(cmd.pid);
                if (!pid || pid <= 0) {
                    break;
                }
                const script = root.lifetime;
                let win = cmd.internal_id ? root.trackedWindows[cmd.internal_id] : null;
                if (!win || win.deleted || Number(win.pid) !== pid) {
                    win = null;
                    const list = KWin.Workspace.windows;
                    for (let i = 0; i < list.length; i++) {
                        const w = list[i];
                        if (w && !w.deleted && Number(w.pid) === pid
                                && !w.internalWindow && !w.popupWindow
                                && !w.dock && !w.desktopWindow) {
                            win = w;
                            if (w.normalWindow) {
                                break;
                            }
                        }
                    }
                }
                if (win && !win.deleted) {
                    root.focusFence++;
                    const fence = root.focusFence;
                    try {
                        if (win.minimized) {
                            win.minimized = false;
                        }
                        const cur = KWin.Workspace.currentDesktop;
                        if (cur && !win.onAllDesktops) {
                            win.desktops = [cur];
                        }
                        KWin.Workspace.activeWindow = win;
                        Qt.callLater(function() {
                            if (script.live && fence === root.focusFence && !win.deleted && !win.minimized) {
                                KWin.Workspace.activeWindow = win;
                            }
                        });
                    } catch (err) {
                        console.warn("AeroGrid ActivateWindow failed:", err);
                    }
                }
                break;
            }
            case "RestoreAll": {
                const sameSession = root.recoveryFence();
                root.wmActive = false;
                if (!sameSession()) break;
                root.closeModalOverlay();
                if (!sameSession()) break;
                const restored = root.restoreAllHiddenSync();
                if (!sameSession()) break;
                const releases = {};
                for (const id of Object.keys(root.windowSignals)) {
                    const generation = root.verifiedRelease(id, root.windowSignals[id], root.trackedWindows[id]);
                    if (generation !== undefined) releases[id] = generation;
                }
                if (!sameSession()) break;
                root.queueEvent({
                    type: "RestoreSummary",
                    token: cmd.token,
                    restored: restored,
                    releases: releases,
                    // Include hides created during recovery. Zero authorizes
                    // daemon WAL removal, so it requires no outstanding owner.
                    failed: root.outstandingRestores()
                });
                break;
            }
            default:
                break;
        }
    }
}
