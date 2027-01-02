// AeroGrid GNOME Shell 46-51 Wayland Bridge (`TDD.md §8.3`, `AGENTS.md §4`).
//
// Design laws strictly enforced here:
// - Zero tree/layout/config logic: every command comes from `aerogrid-daemon` over local UDS NDJSON.
// - Zero `Gio.DataInputStream.read_line*`: bounded 64 KiB `read_bytes_async` + 1 MiB cap (`R1-C3`).
// - Zero `Main.wm._minimizeWindow` monkey-patching: uses `Main.wm.skipNextEffect(actor)`.
// - Zero `global.context.get_backend()` calls: uses `getDefaultSeat(global, Clutter)` (`compat.js`).
// - Synchronous `disable()` disconnecting ALL signals BEFORE restoring hidden windows (`R2-C1`).
// - Exports `/org/aerogrid/GnomeBridge` (`RecoverWindows() -> u`) on GNOME Shell's own bus (`R2-C5`).

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';

import * as Config from 'resource:///org/gnome/shell/misc/config.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';

import {
    extractGnomeMonitors,
    extractGnomeWindowSnapshot,
    getDefaultSeat,
    normalizeModalKeyval,
    safeUnmaximize,
    toPlainRect,
} from './compat.js';
import {
    BoundedNdjsonReader,
    READ_CHUNK_BYTES,
    encodeNdjsonLine,
} from './protocol.js';

// Top-level `Gio._promisify` only (never called inside `enable()`, `R1-L1`).
Gio._promisify(Gio.SocketClient.prototype, 'connect_async', 'connect_finish');
Gio._promisify(Gio.InputStream.prototype, 'read_bytes_async', 'read_bytes_finish');
Gio._promisify(Gio.OutputStream.prototype, 'write_bytes_async', 'write_bytes_finish');

const BRIDGE_DBUS_PATH = '/org/aerogrid/GnomeBridge';
const BRIDGE_DBUS_XML = `
<node>
  <interface name="org.aerogrid.GnomeBridge">
    <method name="RecoverWindows">
      <arg type="u" direction="out" name="restored"/>
    </method>
    <method name="FenceAndRecoverWindows">
      <arg type="u" direction="in" name="daemon_pid"/>
      <arg type="u" direction="out" name="restored"/>
    </method>
  </interface>
</node>`;

const RECONNECT_BACKOFF_MS = [500, 1000, 2000, 3000];
const DISCONNECT_RESTORE_MS = 3000;
const MAX_WAITING_FRAMES = 256;
const FIRST_FRAME_FALLBACK_MS = 250;
const MODAL_ESCAPE_FAILSAFE_MS = 500;
const TRAY_WARNING_MAX_CHARS = 56;

function truncateTrayLabel(text, maxChars = TRAY_WARNING_MAX_CHARS) {
    const cleaned = String(text ?? '').replace(/[\x00-\x1f\x7f\s]+/g, ' ').trim();
    const chars = Array.from(cleaned);
    if (chars.length <= maxChars) {
        return cleaned;
    }
    if (maxChars <= 0) {
        return '';
    }
    if (maxChars === 1) {
        return '…';
    }
    return `${chars.slice(0, maxChars - 1).join('').trimEnd()}…`;
}

function walWarningLabel(warning) {
    // Keep the cause visible even with two 20-digit IDs; never round them through Number.
    const match = String(warning).match(/^WAL commit failed \(plan=(\d{1,20}), wal_seq=(\d{1,20})\): (.+)$/);
    if (match) {
        const [, plan, seq, reason] = match;
        if (reason.endsWith('(os error 17)'))
            return `WAL #${seq}: EEXIST P${plan}`;
        if (/^WAL commit exceeded bounded timeout \(\d+ms\)$/.test(reason))
            return `WAL #${seq}: timeout P${plan}`;
    }
    return truncateTrayLabel(`WAL Warning: ${warning}`);
}

export default class AeroGridGnomeBridge extends Extension {
    enable() {
        this._destroyed = false;
        this._cancellable = null;
        this._daemonPid = null;
        this._recovering = false;
        this._connection = null;
        this._dispatchingCommand = false;
        this._inputStream = null;
        this._outputStream = null;
        this._writeQueue = [];
        this._refreshPending = false;
        this._resumeReader = null;
        this._writing = false;
        this._reader = new BoundedNdjsonReader();
        this._reconnectAttempt = 0;

        this._wmActive = true;
        this._virtualPointer = null;

        this._trackedWindows = new Map(); // windowId -> { win, signals, pending }
        this._hiddenByAerogrid = new Set(); // windowId
        this._pendingMinimizeOps = new Map(); // windowId -> count
        this._firstFrameTimers = new Map(); // windowId -> sourceId
        this._firstFrameSignals = new Map(); // windowId -> { actor, ffId }

        this._grabbedActions = new Map(); // action -> { bindingId, name }
        this._modalActive = false;
        this._modalActor = null;
        this._modalGrab = null;
        this._modalBindings = [];
        this._modalEscapeTimer = 0;

        this._reconnectTimer = 0;
        this._disconnectRestoreTimer = 0;

        this._globalSignals = [];
        this._indicator = null;
        this._panelLabel = null;
        this._dbusExport = null;

        this._setupDbusRecovery();
        this._setupPanelIndicator();
        this._connectGlobalSignals();
        this._adoptExistingWindows();
        this._scheduleReconnect(0);
    }

    disable() {
        // Strictly synchronous teardown (`AGENTS.md §4`, `R2-C1`):
        // 1. Stop timers and cancel async I/O.
        this._destroyed = true;
        if (this._cancellable) {
            this._cancellable.cancel();
            this._cancellable = null;
        }
        if (this._reconnectTimer) {
            GLib.Source.remove(this._reconnectTimer);
            this._reconnectTimer = 0;
        }
        this._clearDisconnectTimer();
        this._clearModalTimer();
        for (const srcId of this._firstFrameTimers.values()) {
            GLib.Source.remove(srcId);
        }
        this._firstFrameTimers.clear();
        for (const { actor, ffId } of this._firstFrameSignals.values()) {
            try {
                actor.disconnect(ffId);
            } catch {
                // Actor already disposed.
            }
        }
        this._firstFrameSignals.clear();
        this._virtualPointer = null;

        // 2. Unexport D-Bus recovery object.
        if (this._dbusExport) {
            this._dbusExport.unexport();
            this._dbusExport = null;
        }

        // 3. Release modal grab and all accelerators.
        this._exitModalMode();
        this._clearAllAccelerators();

        // 4. Destroy panel indicator.
        if (this._panelLabel) {
            this._panelLabel.destroy();
            this._panelLabel = null;
        }
        if (this._indicator) {
            this._indicator.destroy();
            this._indicator = null;
        }
        // 5. Disconnect ALL signals strictly BEFORE un-minimizing hidden windows (`R2-C1`).
        for (const { obj, id } of this._globalSignals) {
            try {
                obj.disconnect(id);
            } catch {
                // Object already disposed during shell shutdown.
            }
        }
        this._globalSignals = [];

        const trackedSnapshot = Array.from(this._trackedWindows.entries());
        for (const [, entry] of trackedSnapshot) {
            for (const sigId of entry.signals) {
                try {
                    entry.win.disconnect(sigId);
                } catch {
                    // Window already unmanaged.
                }
            }
        }
        this._trackedWindows.clear();

        // 6. Synchronously restore every window hidden by AeroGrid so screen lock never strands windows.
        for (const [winId, entry] of trackedSnapshot) {
            if (this._hiddenByAerogrid.has(winId) || entry.unresolvedHide) {
                try {
                    // Last chance to undo an uninterrupted hide. Unminimize is
                    // idempotent; never suppress a future effect on an unknown state.
                    const minimized = this._readMinimized(entry.win);
                    if (minimized === false) continue;
                    const actor = minimized && entry.win.get_compositor_private?.();
                    if (actor) {
                        Main.wm.skipNextEffect(actor);
                    }
                    entry.win.unminimize();
                } catch {
                    // Window disappeared concurrently.
                }
            }
        }
        this._hiddenByAerogrid.clear();
        this._pendingMinimizeOps.clear();

        // 7. Close UDS socket.
        this._closeSocket();
    }

    // --- D-Bus Recovery Interface on GNOME Shell's own bus (`R2-C5`, `R1-H5`) ---

    _setupDbusRecovery() {
        const impl = {
            // A separate member lets shutdown reject an unfenced legacy bridge.
            FenceAndRecoverWindows: daemonPid => {
                // A timed-out method call may still arrive after s.lock handoff.
                if (!daemonPid || (this._daemonPid && this._daemonPid !== daemonPid)) {
                    throw new Error('FenceAndRecoverWindows: different daemon');
                }
                return impl.RecoverWindows();
            },
            RecoverWindows: () => {
                // D-Bus can overtake even a fully decoded UDS batch. Retire
                // the reader before inspecting ownership, including at zero.
                if (this._destroyed || this._dispatchingCommand || this._recovering) {
                    throw new Error('RecoverWindows: bridge not quiescent');
                }
                this._closeSocket();
                this._clearDisconnectTimer();
                try {
                    const { restored, failed } = this._recoverAllHiddenSync();
                    if (failed) {
                        throw new Error(`RecoverWindows: ${failed} owned hides unresolved`);
                    }
                    return restored;
                } finally {
                    this._retryDisconnected();
                }
            },
        };
        this._dbusExport = Gio.DBusExportedObject.wrapJSObject(BRIDGE_DBUS_XML, impl);
        this._dbusExport.export(Gio.DBus.session, BRIDGE_DBUS_PATH);
    }

    _readMinimized(win) {
        try {
            return Boolean(win.minimized);
        } catch {
            return null;
        }
    }

    _resolveHide(winId, entry, evidence, minimized) {
        // A read can synchronously retire the registration or its evidence.
        if (this._trackedWindows.get(winId) !== entry || entry.unresolvedHide !== evidence) return false;
        if (evidence) {
            delete entry.unresolvedHide;
            if (minimized) this._hiddenByAerogrid.add(winId);
        }
        return true;
    }

    _restoreOwnedHide(winId, entry, recovery = null) {
        if (entry.readingMinimize) return false;
        const evidence = entry.unresolvedHide;
        if (!evidence && !this._hiddenByAerogrid.has(winId)) return true;
        const { win } = entry;
        const minimized = win.minimized;
        if (!this._resolveHide(winId, entry, evidence, minimized)) return false;
        const owned = () => this._trackedWindows.get(winId) === entry && this._hiddenByAerogrid.has(winId);
        if (minimized) {
            if (!owned()) return false;
            const actor = win.get_compositor_private?.();
            if (!owned()) return false;
            if (actor) {
                Main.wm.skipNextEffect(actor);
            }
            if (!owned()) return false;
            const stillMinimized = win.minimized;
            if (!owned()) return false;
            if (stillMinimized) return this._setMinimized(winId, entry, false, recovery);
        }
        this._hiddenByAerogrid.delete(winId);
        return true;
    }

    _recoverAllHiddenSync() {
        this._recovering = true;
        this._wmActive = false;
        try {
            return this._releaseHiddenSync();
        } finally {
            this._recovering = false;
        }
    }

    _releaseHiddenSync() {
        this._exitModalMode();
        this._clearAllAccelerators();
        const summary = { restored: 0, failed: 0 };
        // Restoring one window can synchronously release or replace another.
        const owners = Array.from(this._hiddenByAerogrid, id => [id, this._trackedWindows.get(id)]);
        for (const [id, entry] of this._trackedWindows) {
            if (entry.unresolvedHide) owners.push([id, entry]);
        }
        for (const [winId, entry] of owners) {
            if (!entry || this._trackedWindows.get(winId) !== entry) {
                continue;
            }
            try {
                this._restoreOwnedHide(winId, entry, summary);
            } catch {
                // Continue the batch. Only remaining live ownership is a failure.
            }
        }
        for (const id of this._hiddenByAerogrid) {
            if (this._trackedWindows.has(id)) summary.failed++;
            else this._hiddenByAerogrid.delete(id);
        }
        for (const entry of this._trackedWindows.values()) {
            if (entry.unresolvedHide) summary.failed++;
        }
        return summary;
    }

    // --- Panel Tray Indicator (`PanelMenu.Button`, constructed in `enable()` only) ---

    _setupPanelIndicator() {
        this._indicator = new PanelMenu.Button(0.0, 'AeroGrid', false);
        this._panelLabel = new St.Label({
            text: '1',
            y_align: Clutter.ActorAlign.CENTER,
        });
        this._indicator.add_child(this._panelLabel);
        this._rebuildTrayMenu({
            active_workspace: '1',
            active_mode: 'main',
            enabled: true,
            read_only: false,
            workspaces: ['1'],
        });
        Main.panel.addToStatusArea('aerogrid', this._indicator);
    }

    _workspaceApps(ids, count, tokens) {
        if (!Array.isArray(ids) || ids.length !== count || new Set(ids).size !== count)
            return null;
        try {
            const tracker = Shell.WindowTracker.get_default();
            const apps = new Map();
            const aligned = Array.isArray(tokens) && tokens.length === count;
            for (const [index, id] of ids.entries()) {
                const entry = Number.isSafeInteger(id) && this._trackedWindows.get(id);
                if (!entry) continue;
                const tracked = tracker.get_window_app(entry.win);
                // Window-backed Shell apps may use the window title as their name.
                const app = tracked && !tracked.is_window_backed() ? tracked : null;
                const name = app?.get_name() || entry.win.get_sandboxed_app_id?.() ||
                    entry.win.get_wm_class?.() || 'Application';
                const key = app ?? entry;
                const group = apps.get(key) ?? { app, name, total: 0, token: 0 };
                group.total++;
                if (aligned && Number.isSafeInteger(tokens[index]) && tokens[index] > 0)
                    group.token ||= tokens[index];
                apps.set(key, group);
            }
            return [...apps.values()];
        } catch {
            return null;
        }
    }

    _workspaceIcons(apps, count, interactive) {
        if (apps.length > 6 || apps.reduce((n, group) => n + group.total, 0) !== count)
            return null;
        try {
            const row = new St.BoxLayout({
                x_expand: true, x_align: Clutter.ActorAlign.END,
                y_align: Clutter.ActorAlign.CENTER, style: 'spacing: 6px;',
            });
            for (const { app, name, total, token } of apps) {
                if (!app?.get_icon()) return null;
                const icon = app.create_icon_texture(18);
                if (!icon) return null;
                icon.accessible_name = name;
                if (interactive && token) {
                    const button = new St.Button({
                        child: icon, can_focus: true, track_hover: true,
                        style_class: 'button', style: 'padding: 3px;',
                        accessible_name: `${name} settings`,
                    });
                    button.connect('clicked', () => {
                        this._indicator.menu.close();
                        this._send({ type: 'TrayAction', action: 'AppSettings', token });
                    });
                    row.add_child(button);
                } else {
                    row.add_child(icon);
                }
                if (total > 1) row.add_child(new St.Label({ text: String(total) }));
            }
            return row;
        } catch {
            // A window can close while its last snapshot is still in flight.
            return null;
        }
    }

    _rebuildTrayMenu(state) {
        if (!this._indicator) {
            return;
        }
        const ws = state.active_workspace || '1';
        const workspaceLabel = name => {
            const label = state.workspace_labels?.[name];
            return typeof label === 'string' && label ? `[${name}] ${label}` : name;
        };
        const modeTag =
            state.active_mode && state.active_mode !== 'main' ? ` [${state.active_mode}]` : '';
        const offTag = state.enabled ? '' : ' (off)';
        this._panelLabel.set_text(`${ws}${modeTag}${offTag}`);

        this._indicator.menu.removeAll();
        if (state.wal_warning) {
            const walWarn = new PopupMenu.PopupMenuItem(walWarningLabel(state.wal_warning));
            walWarn.setSensitive(false);
            this._indicator.menu.addMenuItem(walWarn);
        }
        if (state.login_item_warning) {
            const detail = String(state.login_item_warning).replace(
                /^start-at-login warning:\s*/i,
                ''
            );
            const loginWarn = new PopupMenu.PopupMenuItem(
                truncateTrayLabel(`Autostart Warning: ${detail}`)
            );
            loginWarn.setSensitive(false);
            this._indicator.menu.addMenuItem(loginWarn);
        }
        if (state.active_mode && state.active_mode !== 'main') {
            const exitItem = new PopupMenu.PopupMenuItem(
                `Exit '${state.active_mode}' -> main`
            );
            exitItem.connect('activate', () =>
                this._send({ type: 'TrayAction', action: 'ExitModeToMain' })
            );
            this._indicator.menu.addMenuItem(exitItem);
        }

        const interactive = Boolean(state.enabled && !state.read_only);
        const workspaces = Array.isArray(state.workspaces) ? state.workspaces : [];
        const counts = state.workspace_window_counts;
        // Older daemons send just names. A partial snapshot must not mislabel a workspace.
        const grouped = Array.isArray(counts) && counts.length === workspaces.length &&
            counts.every(count => Number.isSafeInteger(count) && count >= 0);
        const ids = state.workspace_window_ids;
        const aligned = grouped && Array.isArray(ids) && ids.length === workspaces.length;
        const tokens = state.workspace_window_tokens;
        const hasTokens = state.config_editor === true && Array.isArray(tokens) &&
            tokens.length === workspaces.length;
        let empty = null;
        for (const [index, name] of workspaces.entries()) {
            const count = grouped ? counts[index] : null;
            const apps = aligned && count && this._workspaceApps(ids[index], count,
                hasTokens ? tokens[index] : null);
            const icons = apps && this._workspaceIcons(apps, count, interactive);
            const suffix = count && !icons ? `    ${count} window${count === 1 ? '' : 's'}` : '';
            const label = workspaceLabel(name);
            const item = new PopupMenu.PopupMenuItem(
                `${name === ws ? '• ' : '  '}${label}${suffix}`
            );
            if (icons) item.add_child(icons);
            item.setSensitive(interactive);
            item.connect('activate', () =>
                this._send({ type: 'TrayAction', action: 'SwitchWorkspace', workspace: name })
            );
            if (count === 0) {
                empty ??= new PopupMenu.PopupSubMenuMenuItem('Empty Workspaces');
                empty.menu.addMenuItem(item);
            } else {
                this._indicator.menu.addMenuItem(item);
            }
        }
        if (empty) {
            this._indicator.menu.addMenuItem(empty);
        }
        this._indicator.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        const toggleItem = new PopupMenu.PopupMenuItem(
            state.enabled ? 'Disable AeroGrid' : 'Enable AeroGrid'
        );
        toggleItem.setSensitive(!state.read_only);
        toggleItem.connect('activate', () =>
            this._send({ type: 'TrayAction', action: 'ToggleEnable' })
        );
        this._indicator.menu.addMenuItem(toggleItem);

        if (state.config_editor === true) {
            const settingsItem = new PopupMenu.PopupMenuItem('Settings…');
            const allowed = !state.read_only;
            settingsItem.setSensitive(allowed);
            settingsItem.connect('activate', () => {
                if (allowed) this._send({ type: 'TrayAction', action: 'EditConfig' });
            });
            this._indicator.menu.addMenuItem(settingsItem);

            const appRulesItem = new PopupMenu.PopupMenuItem('App Rules…');
            appRulesItem.setSensitive(allowed);
            appRulesItem.connect('activate', () => {
                if (allowed) this._send({ type: 'TrayAction', action: 'OpenAppRules' });
            });
            this._indicator.menu.addMenuItem(appRulesItem);
        }

        const recoverItem = new PopupMenu.PopupMenuItem('Recover Windows');
        recoverItem.setSensitive(!state.read_only);
        recoverItem.connect('activate', () =>
            this._send({ type: 'TrayAction', action: 'RecoverWindows' })
        );
        this._indicator.menu.addMenuItem(recoverItem);

        const quitItem = new PopupMenu.PopupMenuItem('Quit AeroGrid');
        quitItem.connect('activate', () =>
            this._send({ type: 'TrayAction', action: 'Quit' })
        );
        this._indicator.menu.addMenuItem(quitItem);
    }

    // --- Global Compositor Signal Wiring ---

    _connectSignal(obj, signal, handler) {
        if (!obj || typeof obj.connect !== 'function') {
            return;
        }
        const id = obj.connect(signal, handler);
        this._globalSignals.push({ obj, id });
    }

    _connectGlobalSignals() {
        this._gestureSerial = 0;
        this._grabWindowId = null;
        this._connectSignal(global.display, 'window-created', (_disp, win) => {
            this._onWindowCreated(win, true);
        });
        this._connectSignal(global.display, 'notify::focus-window', () => {
            const win = global.display.focus_window;
            const winId = win ? Number(win.get_id()) : null;
            this._send({
                type: 'WindowFocused',
                window_id: winId,
                explicit_user_click: false,
            });
        });
        this._connectSignal(global.display, 'accelerator-activated', (_disp, action) => {
            const info = this._grabbedActions.get(action);
            if (info) {
                this._send({ type: 'HotkeyTriggered', binding_id: info.bindingId });
            }
        });
        this._connectSignal(global.display, 'grab-op-begin', (_disp, win, grabOp) => {
            if (!win || !this._isInteractiveDragGrab(grabOp)) {
                return;
            }
            const moving = grabOp === Meta.GrabOp.MOVING ||
                grabOp === Meta.GrabOp.MOVING_UNCONSTRAINED;
            const alt = Boolean(global.get_pointer()[2] & Clutter.ModifierType.MOD1_MASK);
            this._grabWindowId = Number(win.get_id());
            this._send({
                type: 'UserDragStarted',
                window_id: this._grabWindowId,
                gesture_id: ++this._gestureSerial,
                alt_move_start: moving && alt ? toPlainRect(win.get_frame_rect()) : null,
            });
        });
        this._connectSignal(global.display, 'grab-op-end', (_disp, win, grabOp) => {
            if (!win || !this._isInteractiveDragGrab(grabOp)) {
                return;
            }
            if (this._grabWindowId !== Number(win.get_id())) {
                return;
            }
            this._grabWindowId = null;
            const [px, py] = global.get_pointer();
            this._send({
                type: 'UserDragEnded',
                gesture_id: this._gestureSerial,
                window_id: Number(win.get_id()),
                final_rect: toPlainRect(win.get_frame_rect()),
                pointer: { x: Math.round(px), y: Math.round(py) },
            });
        });
        // Mutter can publish the panel's new strut after monitors-changed.
        // Ignore duplicate work-area signals: a topology event cancels a drag.
        const updateMonitors = () => {
            if (!this._connection || this._destroyed) {
                return;
            }
            const monitors = extractGnomeMonitors(global, Main.layoutManager);
            const signature = JSON.stringify(monitors);
            if (signature === this._monitorSignature) {
                return;
            }
            this._monitorSignature = signature;
            this._send({ type: 'MonitorsChanged', monitors });
        };
        this._connectSignal(Main.layoutManager, 'monitors-changed', updateMonitors);
        this._connectSignal(global.display, 'workareas-changed', updateMonitors);
        this._connectSignal(global.workspace_manager, 'active-workspace-changed', () => {
            if (!this._wmActive) {
                return;
            }
            const activeIdx = global.workspace_manager.get_active_workspace_index();
            if (activeIdx !== 0) {
                const ws0 = global.workspace_manager.get_workspace_by_index(0);
                if (ws0) {
                    ws0.activate(global.get_current_time());
                }
            }
        });
    }

    _isInteractiveDragGrab(grabOp) {
        return (
            grabOp === Meta.GrabOp.MOVING ||
            grabOp === Meta.GrabOp.MOVING_UNCONSTRAINED ||
            grabOp === Meta.GrabOp.RESIZING_NW ||
            grabOp === Meta.GrabOp.RESIZING_N ||
            grabOp === Meta.GrabOp.RESIZING_NE ||
            grabOp === Meta.GrabOp.RESIZING_E ||
            grabOp === Meta.GrabOp.RESIZING_SE ||
            grabOp === Meta.GrabOp.RESIZING_S ||
            grabOp === Meta.GrabOp.RESIZING_SW ||
            grabOp === Meta.GrabOp.RESIZING_W
        );
    }

    _adoptExistingWindows() {
        const actors = global.get_window_actors();
        for (const actor of actors) {
            const win = actor.get_meta_window?.();
            if (win) {
                this._onWindowCreated(win, false);
            }
        }
    }

    _onWindowCreated(win, isNewlyCreated) {
        const winId = Number(win.get_id());
        if (this._trackedWindows.has(winId)) {
            return;
        }
        const signals = [];
        const entry = { win, signals, pending: true };
        const current = () => !this._destroyed && this._trackedWindows.get(winId) === entry;
        const usable = () => {
            const rect = win.get_frame_rect();
            return rect.width > 0 && rect.height > 0;
        };
        const minimized = () => win.minimized || this._hiddenByAerogrid.has(winId);
        let settled = false;
        let publishing = false;
        const admit = () => {
            if (!current() || !entry.pending || (!minimized() && !(settled && usable()))) {
                return;
            }
            // Pinning can synchronously emit geometry. A dropped/offline creation
            // must already be visible to the next authoritative Hello.
            entry.pending = false;
            publishing = true;
            try {
                this._clearFirstFrame(winId);
                this._pinWindowToWorkspace0(win);
                if (current()) {
                    this._send({
                        type: 'WindowCreated',
                        window: extractGnomeWindowSnapshot(win, Meta),
                    });
                }
            } finally {
                publishing = false;
            }
        };
        const addSig = (sig, fn) => {
            try {
                signals.push(win.connect(sig, () => {
                    if (current()) fn();
                }));
            } catch {
                // Signal unavailable on this GNOME Shell version.
            }
        };

        addSig('unmanaged', () => this._onWindowUnmanaged(winId));
        const geometry = () => {
            if (entry.pending) admit();
            else if (!publishing) this._emitGeometryObserved(win);
        };
        addSig('position-changed', geometry);
        addSig('size-changed', geometry);
        addSig('notify::title', () => {
            this._send({
                type: 'WindowTitleChanged',
                window_id: winId,
                title: win.get_title() || '',
            });
        });
        addSig('notify::fullscreen', () => {
            this._send({
                type: 'WindowStateChanged',
                window_id: winId,
                is_native_fullscreen: Boolean(win.is_fullscreen()),
            });
        });
        addSig('notify::minimized', () => {
            if (entry.pending) admit();
            else this._onWindowMinimizedChanged(win, winId);
        });
        addSig('notify::shortcuts-inhibited', () => {
            // Observe `notify::shortcuts-inhibited` on `Meta.Window` (`R1-H1`).
            if (win.shortcuts_inhibited && this._modalActive) {
                this._exitModalMode();
            }
        });

        this._trackedWindows.set(winId, entry);

        if (!isNewlyCreated && (minimized() || usable())) {
            entry.pending = false;
            return;
        }
        if (minimized()) {
            admit();
            return;
        }

        // The fallback substitutes for a missing first-frame signal, not for
        // actual geometry. Size/position notifications finish a late map.
        const actor = win.get_compositor_private?.();
        if (actor && typeof actor.connect === 'function') {
            try {
                const ffId = actor.connect('first-frame', () => {
                    settled = true;
                    admit();
                });
                this._firstFrameSignals.set(winId, { actor, ffId });
            } catch {
                // A missing actor signal must not prevent arming the fallback.
            }
        }
        const fallbackId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT,
            FIRST_FRAME_FALLBACK_MS,
            () => {
                if (current() && entry.pending) {
                    this._firstFrameTimers.delete(winId);
                    settled = true;
                    admit();
                }
                return GLib.SOURCE_REMOVE;
            }
        );
        this._firstFrameTimers.set(winId, fallbackId);
    }

    _pinWindowToWorkspace0(win) {
        if (!this._wmActive || win.is_on_all_workspaces?.()) {
            return;
        }
        const ws0 = global.workspace_manager.get_workspace_by_index(0);
        if (ws0 && win.get_workspace?.() !== ws0) {
            try {
                win.change_workspace(ws0);
            } catch {
                // Window unmanaged or sticky.
            }
        }
    }

    _clearFirstFrame(winId) {
        const timerId = this._firstFrameTimers.get(winId);
        if (timerId) {
            GLib.Source.remove(timerId);
            this._firstFrameTimers.delete(winId);
        }
        const ffEntry = this._firstFrameSignals.get(winId);
        if (ffEntry) {
            this._firstFrameSignals.delete(winId);
            try {
                ffEntry.actor.disconnect(ffEntry.ffId);
            } catch {
                // Actor already disposed.
            }
        }
    }

    _onWindowUnmanaged(winId) {
        this._clearFirstFrame(winId);
        const entry = this._trackedWindows.get(winId);
        if (entry) {
            for (const sigId of entry.signals) {
                try {
                    entry.win.disconnect(sigId);
                } catch {
                    // Already disconnected.
                }
            }
            this._trackedWindows.delete(winId);
        }
        this._hiddenByAerogrid.delete(winId);
        this._pendingMinimizeOps.delete(winId);
        this._send({ type: 'WindowDestroyed', window_id: winId });
    }

    _emitGeometryObserved(win) {
        const [, , mods] = global.get_pointer();
        const leftMouseDown = Boolean(mods & Clutter.ModifierType.BUTTON1_MASK);
        this._send({
            type: 'WindowGeometryObserved',
            window_id: Number(win.get_id()),
            rect: toPlainRect(win.get_frame_rect()),
            left_mouse_down: leftMouseDown,
        });
    }

    _incPendingMinimize(winId) {
        this._pendingMinimizeOps.set(winId, (this._pendingMinimizeOps.get(winId) || 0) + 1);
    }

    _setMinimized(winId, entry, target, recovery = null) {
        if (entry.minimizeAttempt) return false;
        const { win } = entry;
        const attempt = { target, observed: false, interrupted: false };
        entry.minimizeAttempt = attempt;
        this._incPendingMinimize(winId);
        let applied = false;
        try {
            if (target) {
                win.minimize();
            } else {
                win.unminimize();
            }
        } finally {
            // Mutter can throw after notifying. A refused restore retains ownership,
            // but a restore followed by a user minimize must never be retried.
            const current = () => this._trackedWindows.get(winId) === entry;
            let minimized;
            try {
                if (current()) minimized = win.minimized;
            } catch {
                // Fall back to a confirmed notification. Without one, leave a
                // refused restore retryable and never acknowledge an unknown hide.
                if (attempt.observed) minimized = target;
            } finally {
                delete entry.minimizeAttempt;
            }
            if (current()) {
                applied = !attempt.interrupted && minimized === target;
                if (!applied) this._pendingMinimizeOps.delete(winId);
                if (target && !attempt.interrupted && minimized === undefined) {
                    // Keep recovery evidence on this registration only. No
                    // WindowHidden or restore authority until a read confirms it.
                    entry.unresolvedHide = attempt;
                    this._hiddenByAerogrid.delete(winId);
                } else if (target && applied) {
                    this._hiddenByAerogrid.add(winId);
                } else if (target || minimized === false || attempt.observed) {
                    const owned = this._hiddenByAerogrid.delete(winId);
                    if (owned && applied && recovery) recovery.restored++;
                }
            }
        }
        return applied;
    }

    _onWindowMinimizedChanged(win, winId) {
        const entry = this._trackedWindows.get(winId);
        if (entry?.win !== win) return;
        // A delayed echo is indistinguishable from a new user minimize. Give
        // the user priority before any fallible or reentrant property read.
        delete entry.unresolvedHide;
        const attempt = entry.minimizeAttempt;
        const revoke = () => {
            if (attempt) attempt.interrupted = true;
            this._hiddenByAerogrid.delete(winId);
            this._pendingMinimizeOps.delete(winId);
        };
        // A property read can dispatch more notifications. Classify the newest
        // sample only after all reads unwind, preserving known duplicates.
        const read = entry.readingMinimize ?? { count: 0, mixed: false };
        entry.readingMinimize = read;
        const sequence = ++read.count;
        const sample = this._readMinimized(win);
        if (read.previous !== undefined && read.previous !== sample) read.mixed = true;
        read.previous = sample;
        if (sequence === read.count) read.latest = sample;
        if (sequence !== 1) return;
        delete entry.readingMinimize;
        if (this._trackedWindows.get(winId) !== entry) return;
        const minimized = read.latest;
        if (read.mixed || (read.count > 1 && minimized === null) || attempt?.unreadableEcho) revoke();
        if (minimized === null) {
            // A single unreadable echo consumes the setter's notification but
            // needs a final read for proof. Any later change supersedes it.
            if (attempt && !attempt.observed && !attempt.interrupted) {
                attempt.unreadableEcho = true;
                this._pendingMinimizeOps.delete(winId);
            } else {
                revoke();
            }
            return;
        }
        if (attempt && !attempt.interrupted) {
            if (minimized === attempt.target) {
                attempt.observed = true;
                this._pendingMinimizeOps.delete(winId);
                return;
            }
            // A duplicate of the initial state is not a transition.
            if (!attempt.observed) return;
            revoke();
        }
        const pending = this._pendingMinimizeOps.get(winId) || 0;
        if (pending > 0 && minimized !== this._hiddenByAerogrid.has(winId)) {
            // A lost echo must not swallow a later transition in the opposite direction.
            this._pendingMinimizeOps.delete(winId);
        } else if (pending > 0) {
            if (pending === 1) {
                this._pendingMinimizeOps.delete(winId);
            } else {
                this._pendingMinimizeOps.set(winId, pending - 1);
            }
            return;
        }
        if (this._hiddenByAerogrid.has(winId)) {
            if (!minimized) {
                // External activation (e.g. clicking an icon in Dash/Overview) un-minimized a
                // window on an inactive workspace (`R1-H2`).
                this._hiddenByAerogrid.delete(winId);
                this._send({ type: 'ExternalActivateWindowRequested', window_id: winId });
            }
            return;
        }
        this._send({
            type: 'WindowStateChanged',
            window_id: winId,
            is_minimized: minimized,
        });
    }

    // --- UDS Socket Client & Bounded 64 KiB Async Reader (`R1-C3`, `R1-C6`, `R1-M3`) ---

    _resolveSocketPath() {
        const runtimeDir = GLib.getenv('XDG_RUNTIME_DIR');
        if (runtimeDir && runtimeDir.startsWith('/')) {
            return GLib.build_filenamev([runtimeDir, 'aerogrid', 'aerogrid-gnome.sock']);
        }
        // Match Rust daemon's exact fallback chain (`TDD.md §8.3`, `R1-M3`):
        // `$XDG_RUNTIME_DIR` -> `/run/user/<uid>` (if accessible) -> `$XDG_STATE_HOME` -> `$HOME/.local/state`.
        try {
            const runUser = GLib.get_user_runtime_dir();
            if (runUser && runUser.startsWith('/run/user/') && GLib.file_test(runUser, GLib.FileTest.IS_DIR)) {
                return GLib.build_filenamev([runUser, 'aerogrid', 'aerogrid-gnome.sock']);
            }
        } catch {
            // Fall through to XDG_STATE_HOME.
        }
        const stateHome = GLib.getenv('XDG_STATE_HOME');
        if (stateHome && stateHome.startsWith('/')) {
            return GLib.build_filenamev([stateHome, 'aerogrid', 'aerogrid-gnome.sock']);
        }
        return GLib.build_filenamev([
            GLib.get_home_dir(),
            '.local',
            'state',
            'aerogrid',
            'aerogrid-gnome.sock',
        ]);
    }

    _scheduleReconnect(delayMs) {
        if (this._destroyed || this._reconnectTimer !== 0) {
            return;
        }
        this._reconnectTimer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, delayMs, () => {
            this._reconnectTimer = 0;
            if (!this._destroyed && !this._recovering) {
                const attempt = new Gio.Cancellable();
                this._connectToDaemon(attempt).catch(() => {
                    if (this._cancellable === attempt) {
                        this._handleDisconnect(null);
                    }
                });
            } else if (this._recovering) {
                this._scheduleReconnect(delayMs);
            }
            return GLib.SOURCE_REMOVE;
        });
    }

    async _connectToDaemon(attempt) {
        this._cancellable = attempt;
        const sockPath = this._resolveSocketPath();
        const client = new Gio.SocketClient();
        const addr = new Gio.UnixSocketAddress({ path: sockPath });
        const conn = await client.connect_async(addr, attempt);
        // A successful connect can already be queued when recovery cancels it.
        if (this._destroyed || this._cancellable !== attempt) {
            conn.close(null);
            return;
        }
        this._connection = conn;
        // Retain the peer through the reconnect grace period.
        this._daemonPid = conn.get_socket().get_credentials().get_unix_pid();
        this._grabWindowId = null;
        this._gestureSerial = 0;
        this._inputStream = conn.get_input_stream();
        this._outputStream = conn.get_output_stream();
        this._reader.reset();
        this._send(this._snapshot(true));
        this._reconnectAttempt = 0;
        this._clearDisconnectTimer();

        this._readLoop(conn).catch(() => {
            this._handleDisconnect(conn);
        });
    }

    _snapshot(isReconnect) {
        const windows = [];
        for (const [winId, entry] of this._trackedWindows) {
            if (entry.pending) continue;
            const evidence = entry.unresolvedHide;
            const minimized = this._readMinimized(entry.win);
            if (this._trackedWindows.get(winId) !== entry) continue;
            // Hello has no unknown state. Keep the window out of layout while
            // preserving recovery evidence, without claiming a confirmed hide.
            const snapshot = extractGnomeWindowSnapshot(entry.win, Meta, minimized ?? true);
            if (this._trackedWindows.get(winId) !== entry) continue;
            if (minimized !== null) this._resolveHide(winId, entry, evidence, minimized);
            snapshot.hidden_by_aerogrid = this._hiddenByAerogrid.has(winId);
            windows.push(snapshot);
        }
        const monitors = extractGnomeMonitors(global, Main.layoutManager);
        this._monitorSignature = JSON.stringify(monitors);
        return {
            type: 'Hello',
            protocol_version: 1,
            gnome_shell_version: Config.PACKAGE_VERSION,
            monitors,
            windows,
            is_reconnect: isReconnect,
        };
    }

    async _readLoop(conn) {
        const input = conn.get_input_stream();
        while (!this._destroyed && this._connection === conn) {
            const gbytes = await input.read_bytes_async(
                READ_CHUNK_BYTES,
                GLib.PRIORITY_DEFAULT,
                this._cancellable
            );
            if (this._connection !== conn) {
                return;
            }
            if (!gbytes || gbytes.get_size() === 0) {
                break;
            }
            const chunk = gbytes.toArray();
            const res = this._reader.pushChunk(chunk);
            if (!res.ok) {
                console.warn(`AeroGrid bridge framing error: ${res.error}`);
                break;
            }
            for (const msg of res.messages) {
                // The previous command can synchronously drop this stream.
                if (this._destroyed || this._connection !== conn) {
                    return;
                }
                // Each synchronous command produces at most one token reply.
                // Reserve the last slot for an asynchronous modal exit.
                // Once dirty, fence new commands behind the authoritative
                // snapshot so a continuous RPC stream cannot starve recovery.
                while (this._refreshPending || this._writeQueue.length >= MAX_WAITING_FRAMES - 1) {
                    await new Promise(resolve => { this._resumeReader = resolve; });
                    if (this._destroyed || this._connection !== conn) {
                        return;
                    }
                }
                const wasDispatching = this._dispatchingCommand;
                this._dispatchingCommand = true;
                try {
                    this._handleDaemonMessage(msg);
                } finally {
                    this._dispatchingCommand = wasDispatching;
                }
            }
        }
        this._handleDisconnect(conn);
    }

    _handleDisconnect(expectedConn) {
        if (this._destroyed) {
            return;
        }
        // Ignore stale async errors from an older superseded connection (`R1-C6`).
        if (expectedConn !== null && this._connection !== expectedConn) {
            return;
        }
        this._closeSocket();
        this._retryDisconnected();
    }

    _retryDisconnected() {
        if (this._destroyed || this._connection) {
            return;
        }
        // Arm 3s auto-restore timer so a crashed `aerogrid-daemon` NEVER strands hidden windows (`TDD.md §8.3`).
        if (
            this._disconnectRestoreTimer === 0 &&
            (this._hiddenByAerogrid.size > 0 || this._modalActive || this._grabbedActions.size > 0 ||
                Array.from(this._trackedWindows.values()).some(entry => entry.unresolvedHide))
        ) {
            this._disconnectRestoreTimer = GLib.timeout_add(
                GLib.PRIORITY_DEFAULT,
                DISCONNECT_RESTORE_MS,
                () => {
                    this._disconnectRestoreTimer = 0;
                    if (!this._connection && !this._destroyed) {
                        this._recoverAllHiddenSync();
                    }
                    return GLib.SOURCE_REMOVE;
                }
            );
        }
        if (this._reconnectTimer) {
            return;
        }
        const delay =
            RECONNECT_BACKOFF_MS[Math.min(this._reconnectAttempt, RECONNECT_BACKOFF_MS.length - 1)];
        this._reconnectAttempt++;
        this._scheduleReconnect(delay);
    }

    _closeSocket() {
        const attempt = this._cancellable;
        this._cancellable = null;
        attempt?.cancel();
        this._writeQueue = [];
        this._refreshPending = false;
        this._resumeReader?.();
        this._resumeReader = null;
        this._writing = false;
        this._reader.reset();
        this._inputStream = null;
        this._outputStream = null;
        if (this._connection) {
            try {
                this._connection.close(null);
            } catch {
                // Already closed.
            }
            this._connection = null;
        }
    }

    _send(msg) {
        if (this._destroyed || !this._connection || !this._outputStream) {
            return;
        }
        const exit = msg.type === 'TrayAction' && msg.action === 'ExitModeToMain';
        // A live app selection is discardable input, not an RPC reply.
        const control = exit || (msg.type !== 'TrayAction' && msg.token !== undefined);
        if (!this._refreshPending && this._writeQueue.length >= MAX_WAITING_FRAMES) {
            // Never replace the line already being written. Discard stale deltas
            // and actions, keeping RPC replies and modal exits in causal order.
            this._writeQueue = this._writeQueue.filter(frame => frame.control);
            this._refreshPending = true;
        }
        if (this._refreshPending && (!control || (exit && this._writeQueue.at(-1)?.exit))) {
            return;
        }
        let bytes;
        try {
            bytes = encodeNdjsonLine(msg);
        } catch (err) {
            if (msg.type === 'Hello') {
                throw err;
            }
            console.warn(`AeroGrid bridge outbound frame dropped: ${err.message}`);
            return;
        }
        this._writeQueue.push({ bytes: new GLib.Bytes(bytes), control, exit });
        if (!this._writing) {
            const conn = this._connection;
            this._drainWrites(conn).catch(() => {
                this._handleDisconnect(conn);
            });
        }
    }

    async _drainWrites(conn) {
        this._writing = true;
        const output = conn.get_output_stream();
        try {
            while (!this._destroyed && this._connection === conn) {
                if (!this._writeQueue.length) {
                    if (!this._refreshPending) {
                        break;
                    }
                    // Sample at drain time, even if no further signal arrives.
                    // A same-stream Hello cancels drag without replaying bindings.
                    this._refreshPending = false;
                    this._send(this._snapshot(false));
                }
                let remaining = this._writeQueue.shift().bytes;
                if (!this._refreshPending) {
                    this._resumeReader?.();
                    this._resumeReader = null;
                }
                // Handle short non-blocking writes without corrupting the NDJSON stream (`R1-C6`).
                while (remaining.get_size() > 0) {
                    if (this._destroyed || this._connection !== conn) {
                        return;
                    }
                    const written = await output.write_bytes_async(
                        remaining,
                        GLib.PRIORITY_DEFAULT,
                        this._cancellable
                    );
                    if (written <= 0) {
                        throw new Error('short write returned 0 bytes');
                    }
                    const size = remaining.get_size();
                    if (written >= size) {
                        break;
                    }
                    remaining = remaining.new_from_bytes(written, size - written);
                }
            }
        } finally {
            if (this._connection === conn) {
                this._writing = false;
            }
        }
    }

    // --- Daemon Command Handlers ---

    _handleDaemonMessage(msg) {
        switch (msg.type) {
            case 'ShowAndMove':
                this._cmdShowAndMove(msg.ops || []);
                break;
            case 'HideAndFocus':
                this._cmdHideAndFocus(msg.hides || [], msg.focus || null);
                break;
            case 'WarpPointer':
                this._cmdWarpPointer(msg.point);
                break;
            case 'SetBindings':
                this._cmdSetBindings(msg);
                break;
            case 'CloseWindow':
                this._cmdCloseWindow(msg.token, msg.window_id);
                break;
            case 'FetchTitles':
                this._cmdFetchTitles(msg.token, msg.window_ids || []);
                break;
            case 'DumpDebugInfo':
                this._cmdDumpDebugInfo(msg.token, msg.window_id);
                break;
            case 'QueryPointer': {
                const [x, y] = global.get_pointer();
                this._send({
                    type: 'PointerPosition',
                    token: msg.token,
                    point: { x: Math.round(x), y: Math.round(y) },
                });
                break;
            }
            case 'SetNativeWindowState':
                this._cmdSetNativeWindowState(msg);
                break;
            case 'UpdateRuntimeConfig':
                this._wmActive = Boolean(msg.wm_active);
                break;
            case 'UpdateTrayState':
                this._rebuildTrayMenu(msg.state || {});
                break;
            case 'RequestFullRefresh': {
                this._send(this._snapshot(false));
                break;
            }
            case 'ActivateWindow':
                this._cmdActivateWindow(msg);
                break;
            case 'RestoreAll': {
                const summary = this._recoverAllHiddenSync();
                this._send({ type: 'RestoreSummary', token: msg.token, ...summary });
                break;
            }
            default:
                break;
        }
    }

    _snapshotTargets(ops) {
        return ops.map(op => {
            const winId = Number(op.window_id);
            const entry = this._trackedWindows.get(winId);
            return { op, winId, entry, pending: entry?.pending };
        });
    }

    _cmdShowAndMove(ops) {
        for (const { op, winId, entry, pending } of this._snapshotTargets(ops)) {
            if (this._trackedWindows.get(winId) !== entry || entry?.pending !== pending) continue;
            if (!entry || pending) {
                this._send({ type: 'WindowDestroyed', window_id: winId });
                continue;
            }
            const win = entry.win;
            const current = () => this._trackedWindows.get(winId) === entry;
            try {
                if (!this._restoreOwnedHide(winId, entry) || !current()) {
                    continue;
                }
                this._pinWindowToWorkspace0(win);
                if (!current()) continue;
                // A fullscreen unhide must leave native geometry alone (`R2-H2`).
                if (!op.is_native_fullscreen) {
                    safeUnmaximize(win);
                    if (!current()) continue;
                    const r = op.target_rect;
                    win.move_resize_frame(false, r.x, r.y, Math.max(1, r.width), Math.max(1, r.height));
                    if (!current()) continue;
                }
                const observed = toPlainRect(win.get_frame_rect());
                if (!current()) continue;
                this._send({
                    type: 'FrameApplied',
                    window_id: winId,
                    tx_gen: op.tx_gen,
                    observed_rect: observed,
                });
            } catch (err) {
                // Only unmanaged (or a missing entry) proves destruction. Let the
                // configure observation/deadline resolve a transient failure.
                console.warn(`AeroGrid ShowAndMove failed for window ${winId}: ${err.message}`);
            }
        }
    }

    _cmdHideAndFocus(hides, focus) {
        const focusEntry = focus && this._trackedWindows.get(Number(focus.window_id));
        const focusPending = focusEntry?.pending;
        for (const { op: h, winId, entry, pending } of this._snapshotTargets(hides)) {
            if (this._trackedWindows.get(winId) !== entry || entry?.pending !== pending) continue;
            if (!entry || pending) {
                this._send({ type: 'WindowDestroyed', window_id: winId });
                continue;
            }
            const win = entry.win;
            // Native calls can synchronously unmanage and re-register the same ID.
            const current = () => this._trackedWindows.get(winId) === entry;
            const evidence = entry.unresolvedHide;
            let minimized = this._readMinimized(win);
            if (minimized === null || !this._resolveHide(winId, entry, evidence, minimized)) continue;
            if (!minimized) {
                const actor = win.get_compositor_private?.();
                if (!current()) continue;
                if (actor) {
                    Main.wm.skipNextEffect(actor);
                    if (!current()) continue;
                }
                minimized = this._readMinimized(win);
                if (minimized === null || !current()) continue;
            }
            // A native minimize can race effect setup even if its signal was lost.
            if (minimized && !this._hiddenByAerogrid.has(winId)) {
                this._send({ type: 'WindowStateChanged', window_id: winId, is_minimized: true });
                continue;
            }
            if (!minimized && !this._setMinimized(winId, entry, true)) continue;
            this._send({ type: 'WindowHidden', window_id: winId, tx_gen: h.tx_gen });
        }
        if (focus) {
            if (focus.window_id !== null) {
                const winId = Number(focus.window_id);
                const current = () => this._trackedWindows.get(winId) === focusEntry;
                const focusable = () => current() && this._readMinimized(focusEntry.win) === false && current();
                if (!focusEntry || focusPending || !focusable()) return;
                focusEntry.win.activate(global.get_current_time());
                // Activation can synchronously retire or re-minimize the target.
                if (!focusable()) return;
            }
            this._send({
                type: 'FocusApplied',
                focus_gen: focus.focus_gen,
                window_id: focus.window_id,
            });
        }
    }

    _cmdActivateWindow(msg) {
        const pid = Number(msg.pid);
        if (!Number.isSafeInteger(pid) || pid <= 0) {
            return;
        }
        let win =
            msg.window_id !== null && msg.window_id !== undefined
                ? this._trackedWindows.get(Number(msg.window_id))?.win || null
                : null;
        if (win && win.get_pid() !== pid) {
            win = null;
        }
        if (!win) {
            for (const actor of global.get_window_actors()) {
                const w = actor.get_meta_window?.();
                if (
                    w &&
                    w.get_pid() === pid &&
                    !w.is_override_redirect() &&
                    w.get_window_type() === Meta.WindowType.NORMAL
                ) {
                    win = w;
                    break;
                }
            }
        }
        if (!win) {
            return;
        }
        try {
            if (!win.is_on_all_workspaces?.()) {
                const activeWs = global.workspace_manager.get_active_workspace();
                if (activeWs) {
                    win.change_workspace(activeWs);
                }
            }
            if (win.minimized) {
                win.unminimize();
            }
            Main.activateWindow(win);
        } catch (err) {
            console.warn(`AeroGrid ActivateWindow failed for pid ${pid}: ${err.message}`);
        }
    }

    _cmdWarpPointer(point) {
        if (!point) {
            return;
        }
        try {
            if (!this._virtualPointer) {
                const seat = getDefaultSeat(global, Clutter);
                if (!seat || typeof seat.create_virtual_device !== 'function') {
                    return;
                }
                this._virtualPointer = seat.create_virtual_device(
                    Clutter.InputDeviceType.POINTER_DEVICE
                );
            }
            // Microsecond monotonic timestamp (`R1-L2`, cached device prevents leaks `R1-H6`).
            this._virtualPointer.notify_absolute_motion(
                GLib.get_monotonic_time(),
                point.x,
                point.y
            );
        } catch {
            this._virtualPointer = null;
        }
    }

    _cmdCloseWindow(token, windowId) {
        const entry = this._trackedWindows.get(Number(windowId));
        if (!entry) {
            this._send({ type: 'CloseResult', token, closed: false, error: 'window not found' });
            return;
        }
        try {
            entry.win.delete(global.get_current_time());
            this._send({ type: 'CloseResult', token, closed: true });
        } catch (err) {
            this._send({ type: 'CloseResult', token, closed: false, error: err.message });
        }
    }

    _cmdFetchTitles(token, windowIds) {
        const entries = [];
        for (const id of windowIds) {
            const entry = this._trackedWindows.get(Number(id));
            entries.push({
                window_id: Number(id),
                title: entry ? entry.win.get_title() || '' : null,
            });
        }
        this._send({ type: 'TitlesResult', token, entries });
    }

    _cmdDumpDebugInfo(token, windowId) {
        const entry = this._trackedWindows.get(Number(windowId));
        if (!entry) {
            this._send({ type: 'DebugInfoResult', token, info: null, error: 'window not found' });
            return;
        }
        const snap = extractGnomeWindowSnapshot(entry.win, Meta);
        this._send({
            type: 'DebugInfoResult',
            token,
            info: JSON.stringify(snap, null, 2),
        });
    }

    _cmdSetNativeWindowState(msg) {
        const entry = this._trackedWindows.get(Number(msg.window_id));
        if (!entry) {
            this._send({
                type: 'NativeWindowStateResult',
                token: msg.token,
                changed: false,
                active: false,
                error: 'window not found',
            });
            return;
        }
        const win = entry.win;
        if (msg.op === 'minimize') {
            const wasMin = Boolean(win.minimized);
            if (!wasMin) {
                win.minimize();
            }
            this._send({
                type: 'NativeWindowStateResult',
                token: msg.token,
                changed: !wasMin,
                active: true,
            });
            return;
        }
        const wasFs = Boolean(win.is_fullscreen());
        const wantFs = msg.fullscreen === null || msg.fullscreen === undefined ? !wasFs : Boolean(msg.fullscreen);
        if (wantFs && !wasFs) {
            win.make_fullscreen();
        } else if (!wantFs && wasFs) {
            win.unmake_fullscreen();
        }
        this._send({
            type: 'NativeWindowStateResult',
            token: msg.token,
            changed: wantFs !== wasFs,
            active: wantFs,
        });
    }

    // --- Hotkey Accelerators & Modal Mode (`R1-H1`, `R1-M3`) ---

    _clearAllAccelerators() {
        for (const [action, info] of this._grabbedActions.entries()) {
            try {
                if (info.name) {
                    Main.wm.allowKeybinding(info.name, Shell.ActionMode.NONE);
                }
                global.display.ungrab_accelerator(action);
            } catch {
                // Ignore stale grabs during teardown.
            }
        }
        this._grabbedActions.clear();
    }

    _cmdSetBindings(msg) {
        this._exitModalMode();
        this._clearAllAccelerators();

        const bindings = Array.isArray(msg.bindings) ? msg.bindings : [];
        if (msg.use_modal_grab) {
            const ok = this._enterModalMode(bindings);
            this._send({
                type: 'BindingsResult',
                token: msg.token,
                mode: msg.mode || '',
                ok,
                warnings: ok ? [] : ['Main.pushModal failed to acquire Clutter seat grab'],
            });
            return;
        }

        const warnings = [];
        for (const b of bindings) {
            if (!b.gtk_accelerator) {
                warnings.push(`skipped binding '${b.raw_notation}': unsupported key`);
                continue;
            }
            const flags = b.repeatable
                ? Meta.KeyBindingFlags.NONE
                : Meta.KeyBindingFlags.IGNORE_AUTOREPEAT;
            const action = global.display.grab_accelerator(b.gtk_accelerator, flags);
            if (action === Meta.KeyBindingAction.NONE) {
                warnings.push(
                    `failed to grab GNOME accelerator '${b.gtk_accelerator}' (${b.raw_notation}); may conflict with GNOME Shell shortcut`
                );
                continue;
            }
            const name = Meta.external_binding_name_for_action(action);
            if (name) {
                Main.wm.allowKeybinding(name, Shell.ActionMode.NORMAL);
            }
            this._grabbedActions.set(action, { bindingId: b.id, name });
        }
        this._send({
            type: 'BindingsResult',
            token: msg.token,
            mode: msg.mode || '',
            ok: true,
            warnings,
        });
    }

    _enterModalMode(bindings) {
        this._modalBindings = bindings;
        const actor = new St.Widget({
            reactive: true,
            x: 0,
            y: 0,
            width: global.stage.width,
            height: global.stage.height,
        });
        Main.layoutManager.uiGroup.add_child(actor);
        let grab = null;
        try {
            grab = Main.pushModal(actor, { actionMode: Shell.ActionMode.NORMAL });
        } catch (err) {
            console.warn(`AeroGrid Main.pushModal threw: ${err.message}`);
            grab = null;
        }
        // Strictly verify Clutter seat keyboard grab succeeded so we NEVER strand a fullscreen
        // reactive actor without keyboard input (`TDD.md §8.3`, `R1-C5`)!
        const seatOk =
            grab &&
            (typeof grab.get_seat_state !== 'function' ||
                (grab.get_seat_state() & Clutter.GrabState.KEYBOARD) !== 0);
        if (!seatOk) {
            if (grab) {
                try {
                    Main.popModal(grab);
                } catch {
                    // Already ungrabbed.
                }
            }
            try {
                Main.layoutManager.uiGroup.remove_child(actor);
                actor.destroy();
            } catch {
                // Already destroyed.
            }
            this._modalBindings = [];
            return false;
        }
        this._modalActive = true;
        this._modalActor = actor;
        this._modalGrab = grab;

        actor.connect('button-press-event', () => {
            this._exitModalMode();
            this._send({ type: 'TrayAction', action: 'ExitModeToMain' });
            return Clutter.EVENT_STOP;
        });

        actor.connect('key-press-event', (_a, event) => {
            const rawKeyval = event.get_key_symbol();
            const isRepeat = Boolean(event.get_flags() & Clutter.EventFlags.REPEAT);
            // Strip NumLock (`MOD2_MASK`) and CapsLock (`LOCK_MASK`) (`R1-H1`).
            const rawState = event.get_state();
            const cleanMask =
                rawState &
                ~(Clutter.ModifierType.LOCK_MASK | Clutter.ModifierType.MOD2_MASK);
            const wantShift = Boolean(cleanMask & Clutter.ModifierType.SHIFT_MASK);
            const wantCtrl = Boolean(cleanMask & Clutter.ModifierType.CONTROL_MASK);
            const wantAlt = Boolean(cleanMask & Clutter.ModifierType.MOD1_MASK);
            const wantSuper = Boolean(cleanMask & Clutter.ModifierType.SUPER_MASK);
            // Normalize shifted letters/punctuation & CapsLock to unshifted level-0 keyval (`R1-C7`).
            const keyval = normalizeModalKeyval(rawKeyval, wantShift);

            for (const b of this._modalBindings) {
                if (
                    b.gdk_keyval === keyval &&
                    Boolean(b.shift) === wantShift &&
                    Boolean(b.ctrl) === wantCtrl &&
                    Boolean(b.alt) === wantAlt &&
                    Boolean(b.super) === wantSuper
                ) {
                    if (!isRepeat || b.repeatable) {
                        this._send({ type: 'HotkeyTriggered', binding_id: b.id });
                    }
                    if (keyval === Clutter.KEY_Escape) {
                        this._armModalEscapeFailsafe();
                    }
                    return Clutter.EVENT_STOP;
                }
            }
            if (keyval === Clutter.KEY_Escape) {
                this._exitModalMode();
                this._send({ type: 'TrayAction', action: 'ExitModeToMain' });
                return Clutter.EVENT_STOP;
            }
            return Clutter.EVENT_STOP;
        });

        return true;
    }

    _armModalEscapeFailsafe() {
        this._clearModalTimer();
        this._modalEscapeTimer = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT,
            MODAL_ESCAPE_FAILSAFE_MS,
            () => {
                this._modalEscapeTimer = 0;
                if (this._modalActive) {
                    this._exitModalMode();
                    // Notify Brain to re-grab `main` accelerators (`R1-M5`).
                    this._send({ type: 'TrayAction', action: 'ExitModeToMain' });
                }
                return GLib.SOURCE_REMOVE;
            }
        );
    }

    _exitModalMode() {
        this._clearModalTimer();
        this._modalActive = false;
        this._modalBindings = [];
        if (this._modalGrab) {
            try {
                Main.popModal(this._modalGrab);
            } catch {
                // Grab already released.
            }
            this._modalGrab = null;
        }
        if (this._modalActor) {
            try {
                Main.layoutManager.uiGroup.remove_child(this._modalActor);
                this._modalActor.destroy();
            } catch {
                // Actor already destroyed.
            }
            this._modalActor = null;
        }
    }

    _clearDisconnectTimer() {
        if (this._disconnectRestoreTimer) {
            GLib.Source.remove(this._disconnectRestoreTimer);
            this._disconnectRestoreTimer = 0;
        }
    }

    _clearModalTimer() {
        if (this._modalEscapeTimer) {
            GLib.Source.remove(this._modalEscapeTimer);
            this._modalEscapeTimer = 0;
        }
    }
}
