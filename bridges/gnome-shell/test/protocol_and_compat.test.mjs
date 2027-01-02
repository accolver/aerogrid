import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { setImmediate } from 'node:timers/promises';
import { URL } from 'node:url';
import * as compat from '../compat.js';

import {
    BoundedNdjsonReader,
    MAX_LINE_BYTES,
    encodeNdjsonLine,
} from '../protocol.js';
import {
    extractGnomeMonitors,
    extractGnomeWindowSnapshot,
    getDefaultSeat,
    getMaximizeFlags,
    normalizeModalKeyval,
    safeUnmaximize,
} from '../compat.js';

// Run the actual extension with a deterministic Gio write scheduler. Only the
// compositor and transport boundary are supplied here; no session bus or display.
function heldBridge(wm = {}, gio = {}, PopupMenu = {}, toolkit = {}) {
    const timers = new Map();
    let sourceId = 0;
    const actors = [];
    const source = readFileSync(new URL('../extension.js', import.meta.url), 'utf8');
    const layoutManager = { monitors: [{ width: 900, height: 600 }] };
    class Bytes extends Uint8Array {
        get_size() { return this.length; }
        new_from_bytes(start, length) { return this.slice(start, start + length); }
    }
    const Bridge = runInNewContext(
        source.slice(source.indexOf('const BRIDGE_DBUS_PATH')).replace('export default ', '') +
        '\nAeroGridGnomeBridge', {
            ...compat, BoundedNdjsonReader, encodeNdjsonLine, console, PopupMenu, READ_CHUNK_BYTES: 65536,
            Gio: { ...gio, DBus: {}, DBusExportedObject: {
                wrapJSObject: (_, impl) => ({ ...impl, export() {} }),
            } },
            Extension: class {}, GLib: {
                Bytes, Source: { remove: id => timers.delete(id) },
                timeout_add(_, delay, callback) {
                    if (delay !== 250) return delay;
                    const id = ++sourceId;
                    timers.set(id, () => { timers.delete(id); callback(); });
                    return id;
                },
            },
            Config: { PACKAGE_VERSION: '46' },
            global: { get_pointer: () => [1, 2, 8], get_current_time: () => 1,
                get_window_actors: () => actors }, Main: { layoutManager, wm },
            Meta: { GrabOp: { MOVING: 1 } }, Clutter: { ModifierType: { MOD1_MASK: 8 } }, ...toolkit,
        });
    const bridge = new Bridge();
    const signals = {};
    bridge._connectSignal = (_, name, handler) => { signals[name] = handler; };
    bridge._connectGlobalSignals();
    bridge._reader = new BoundedNdjsonReader();
    bridge._closeSocket();
    bridge._trackedWindows = new Map();
    bridge._firstFrameTimers = new Map();
    bridge._firstFrameSignals = new Map();
    bridge._pendingMinimizeOps = new Map();
    bridge._globalSignals = [];
    bridge._grabbedActions = new Map([[7, { bindingId: 88 }]]);
    bridge._hiddenByAerogrid = new Set();
    bridge._reconnectAttempt = 0;
    bridge._disconnectRestoreTimer = 0;
    const retries = [];
    bridge._scheduleReconnect = delay => retries.push(delay);
    const wire = [];
    let complete;
    const output = {
        write_bytes_async(bytes) {
            assert.equal(complete, undefined);
            return new Promise(resolve => {
                complete = (count = bytes.length) => {
                    complete = undefined;
                    wire.push(bytes.slice(0, count));
                    resolve(count);
                };
            });
        },
    };
    bridge._outputStream = output;
    bridge._connection = { get_output_stream: () => output, close() {} };
    async function drain() {
        for (let i = 0; complete && i < 300; i++) {
            complete();
            await setImmediate();
        }
        await Promise.resolve();
        assert.equal(bridge._writing, false);
        return new TextDecoder().decode(Uint8Array.from(wire.flatMap(b => [...b])))
            .trim().split('\n').map(line => JSON.parse(line));
    }
    return { bridge, layoutManager, signals, retries, drain, step: n => complete(n), timers, actors };
}

function mappingWindow(id, width = 0, hasActor = true) {
    const callbacks = {};
    const frame = { x: 0, y: 0, width, height: 240 };
    const actor = {
        get_meta_window: () => win,
        connect(name, cb) { callbacks[name] = cb; return 1; },
        disconnect() {}, // Keep stale callbacks callable to exercise lifetime checks.
    };
    const win = {
        get_id: () => id, get_title: () => `editor-${id}`, get_frame_rect: () => frame,
        get_compositor_private: () => hasActor ? actor : null,
        connect: actor.connect, disconnect() {},
    };
    return { callbacks, win, frame, actor };
}

test('enable during mapping and offline readiness preserve established and minimized lifetimes', async () => {
    const { bridge, actors, drain } = heldBridge();
    const mapping = mappingWindow(1);
    const established = mappingWindow(2, 360);
    const minimized = mappingWindow(3);
    minimized.win.minimized = true;
    actors.push(mapping.actor, established.actor, minimized.actor);
    bridge._adoptExistingWindows();
    established.frame.width = 0;
    bridge._hiddenByAerogrid.add(3);
    const ids = reconnect => Array.from(bridge._snapshot(reconnect).windows, w => w.window_id);
    assert.deepEqual(ids(true), [2, 3]);
    assert.deepEqual(ids(false), [2, 3]);
    bridge._cmdFetchTitles(12, [1]);
    assert.equal((await drain())[0].entries[0].title, 'editor-1');
    bridge._closeSocket();
    mapping.frame.width = 360;
    mapping.callbacks['first-frame']();
    assert.deepEqual(ids(true), [1, 2, 3]);
});

test('repeated overflow samples only admitted windows, including creation lost during refresh', async () => {
    const { bridge, drain, signals } = heldBridge();
    const client = mappingWindow(1, 360);
    signals['window-created'](null, client.win);
    const overflow = () => {
        for (let i = 0; i < 258; i++) signals['accelerator-activated'](null, 7);
        assert.equal(bridge._refreshPending, true);
    };
    overflow();
    assert.deepEqual((await drain()).at(-1).windows, []);
    overflow();
    client.callbacks['first-frame']();
    const frames = await drain();
    assert.deepEqual(frames.map(f => f.type), ['HotkeyTriggered', 'Hello', 'HotkeyTriggered', 'Hello']);
    assert.equal(frames.at(-1).windows[0].window_id, 1);
    const other = mappingWindow(2, 360);
    signals['window-created'](null, other.win);
    overflow();
    assert.equal((await drain()).at(-1).windows.length, 1);
    other.callbacks['first-frame']();
    assert.equal((await drain()).at(-1).window.window_id, 2);
});

test('empty fallback waits for usable geometry, even without an actor or first-frame signal', async () => {
    const { bridge, drain, timers } = heldBridge();
    let afterPublication;
    for (const id of [1, 2, 3]) {
        const { win, callbacks, frame, actor } = mappingWindow(id, 0, id !== 1);
        if (id === 2) actor.connect = () => { throw new Error('no first-frame signal'); };
        bridge._onWindowCreated(win, true);
        const timeout = [...timers.values()][0];
        if (id === 3) callbacks['first-frame']();
        timeout();
        assert.equal(bridge._snapshot(false).windows.length, id - 1);
        frame.width = 360;
        bridge._pinWindowToWorkspace0 = () => {
            assert.equal(bridge._snapshot(false).windows.length, id);
            callbacks['position-changed']();
        };
        callbacks['size-changed']();
        afterPublication = callbacks['size-changed'];
        callbacks['first-frame']?.();
        timeout();
    }
    const created = await drain();
    assert.deepEqual(created.map(f => f.type), Array(3).fill('WindowCreated'));
    assert.deepEqual(created.map(f => [f.window.window_id, f.window.frame.width]), [[1, 360], [2, 360], [3, 360]]);
    afterPublication();
    const observed = (await drain()).at(-1);
    assert.equal(observed.type, 'WindowGeometryObserved');
    assert.equal(observed.window_id, 3);
});

test('minimize admits a pending client and zero geometry cannot withdraw ownership', async () => {
    const { bridge, timers, drain } = heldBridge();
    const { win, callbacks } = mappingWindow(1);
    bridge._onWindowCreated(win, true);
    win.minimized = true;
    callbacks['notify::minimized']();
    assert.equal(timers.size, 0);
    callbacks['first-frame']();
    const frames = await drain();
    assert.deepEqual(frames.map(f => f.type), ['WindowCreated']);
    assert.equal(frames[0].window.is_minimized, true);
    assert.equal(bridge._snapshot(false).windows[0].hidden_by_aerogrid, false);
    bridge._hiddenByAerogrid.add(1);
    assert.equal(bridge._snapshot(true).windows[0].hidden_by_aerogrid, true);
});

test('unmanaged, replaced and disabled callbacks cannot admit or cancel another lifetime', async () => {
    const { bridge, drain, timers } = heldBridge();
    const old = mappingWindow(1, 360);
    bridge._onWindowCreated(old.win, true);
    const timeout = [...timers.values()][0];
    old.callbacks.unmanaged();
    const next = mappingWindow(1, 360);
    bridge._onWindowCreated(next.win, true);
    old.callbacks['first-frame']();
    old.callbacks.unmanaged();
    timeout();
    assert.equal(timers.size, 1);
    const current = [...timers.values()][0];
    current();
    assert.deepEqual((await drain()).map(f => f.type), ['WindowDestroyed', 'WindowCreated']);
    const pending = mappingWindow(2, 360);
    bridge._onWindowCreated(pending.win, true);
    const late = [...timers.values()][0];
    bridge._grabbedActions.clear();
    bridge.disable();
    pending.callbacks['first-frame']();
    pending.callbacks['size-changed']();
    late();
    assert.equal(bridge._trackedWindows.size, 0);
    assert.equal(timers.size, 0);
});

test('skipped or re-minimized focus targets never receive FocusApplied', async () => {
    const { bridge, drain } = heldBridge();
    const focus = focus_gen => bridge._cmdHideAndFocus([], { window_id: 42, focus_gen });
    focus(1); // Already unmanaged.
    const win = { minimized: true, activate() { assert.fail('activated minimized window'); } };
    bridge._trackedWindows.set(42, { win });
    focus(2);
    win.minimized = false;
    win.activate = () => { win.minimized = true; };
    focus(3);
    win.minimized = false;
    win.activate = () => { bridge._trackedWindows.set(42, { win }); };
    focus(4);
    let activated = false;
    win.activate = () => { activated = true; };
    focus(5);
    assert.equal(activated, true);
    bridge._cmdHideAndFocus([], { focus_gen: 6 });
    bridge._cmdHideAndFocus([], { window_id: null, focus_gen: 7 });
    assert.deepEqual(await drain(), [
        { type: 'FocusApplied', window_id: 42, focus_gen: 5 },
        { type: 'FocusApplied', window_id: null, focus_gen: 7 },
    ]);
});

function notifyingWindow(bridge, id) {
    const { win, callbacks } = mappingWindow(id, 360, false);
    win.minimized = false;
    win.minimize = () => { win.minimized = true; callbacks['notify::minimized'](); };
    win.unminimize = () => { win.minimized = false; callbacks['notify::minimized'](); };
    bridge._onWindowCreated(win, false);
    return { win, callbacks };
}

for (const phase of ['hide', 'restore']) {
    test(`nested user minimize during ${phase} survives repeated recovery`, async () => {
        const { bridge, drain } = heldBridge();
        const { win } = notifyingWindow(bridge, 1);
        const { minimize, unminimize } = win;
        if (phase === 'hide') {
            win.minimize = () => { minimize(); unminimize(); minimize(); };
        } else {
            win.unminimize = () => { unminimize(); minimize(); win.unminimize = unminimize; };
        }
        bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 7 }] });
        for (const token of [8, 9]) bridge._handleDaemonMessage({ type: 'RestoreAll', token });
        assert.equal(win.minimized, true);
        assert.equal(bridge._hiddenByAerogrid.size, 0);
        assert.equal(bridge._pendingMinimizeOps.size, 0);
        const frames = await drain();
        assert.deepEqual(frames.filter(f => f.type === 'WindowHidden'), phase === 'hide' ? [] :
            [{ type: 'WindowHidden', window_id: 1, tx_gen: 7 }]);
        assert.deepEqual(frames.filter(f => f.type === 'WindowStateChanged').at(-1),
            { type: 'WindowStateChanged', window_id: 1, is_minimized: true });
        assert.deepEqual(frames.filter(f => f.type === 'RestoreSummary'), [8, 9].map(token =>
            ({ type: 'RestoreSummary', token, restored: 0, failed: 0 })));
    });
}

test('duplicate notifications around a single transition preserve recovery ownership', async () => {
    const { bridge, drain } = heldBridge();
    const { win, callbacks } = notifyingWindow(bridge, 1);
    for (const method of ['minimize', 'unminimize']) {
        const apply = win[method];
        win[method] = () => {
            callbacks['notify::minimized']();
            apply();
            callbacks['notify::minimized']();
        };
    }
    bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 7 }] });
    assert.equal(bridge._recoverAllHiddenSync().restored, 1);
    assert.equal(win.minimized, false);
    assert.deepEqual(await drain(), [{ type: 'WindowHidden', window_id: 1, tx_gen: 7 }]);
});

function unreadableHide(bridge, id, failures = 1, accepted = true) {
    const { win, callbacks } = notifyingWindow(bridge, id);
    let minimized = false;
    let remaining = 0;
    Object.defineProperty(win, 'minimized', {
        configurable: true,
        get() {
            if (remaining > 0) {
                remaining--;
                throw new Error('unreadable minimize result');
            }
            return minimized;
        },
        set(value) { minimized = value; },
    });
    win.minimize = () => { minimized = accepted; remaining = failures; };
    bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: id, tx_gen: 7 }] });
    return { win, callbacks, readable() { remaining = 0; }, failNextRead() { remaining = 1; } };
}

test('silent hide with unreadable result is recovered without a speculative acknowledgement', async () => {
    const { bridge, drain } = heldBridge();
    const { win } = unreadableHide(bridge, 1);
    assert.equal(bridge._hiddenByAerogrid.size, 0);
    assert.equal(bridge._pendingMinimizeOps.size, 0);
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 8 });
    assert.equal(win.minimized, false);
    assert.deepEqual(await drain(), [{ type: 'RestoreSummary', token: 8, restored: 1, failed: 0 }]);
});

test('persistent unreadable hide fails recovery until readable and successfully restored', async () => {
    const { bridge, drain } = heldBridge();
    const { win, readable } = unreadableHide(bridge, 1, Infinity);
    const other = unreadableHide(bridge, 2);
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 8 });
    assert.equal(other.win.minimized, false);
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 9 });
    readable();
    const show = win.unminimize;
    win.unminimize = () => {};
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 10 });
    win.unminimize = show;
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 11 });
    assert.equal(win.minimized, false);
    assert.deepEqual(await drain(), [
        { type: 'RestoreSummary', token: 8, restored: 1, failed: 1 },
        { type: 'RestoreSummary', token: 9, restored: 0, failed: 1 },
        { type: 'RestoreSummary', token: 10, restored: 0, failed: 1 },
        { type: 'RestoreSummary', token: 11, restored: 1, failed: 0 },
    ]);
});

test('unreadable hides cannot follow user changes or a reused registration', () => {
    const { bridge } = heldBridge();
    const user = unreadableHide(bridge, 1);
    user.win.unminimize();
    user.win.minimized = true;
    user.callbacks['notify::minimized']();
    const refused = unreadableHide(bridge, 2, 1, false);
    refused.win.minimized = true;
    refused.callbacks['notify::minimized']();
    unreadableHide(bridge, 3).callbacks.unmanaged();
    const replacement = notifyingWindow(bridge, 3);
    replacement.win.minimize();
    const result = bridge._recoverAllHiddenSync();
    assert.equal(result.failed + result.restored, 0);
    for (const { win } of [user, refused, replacement]) assert.equal(win.minimized, true);
});

test('reconnect resolves silent hides from the sampled state without replaying the old ack', async () => {
    const { bridge, drain } = heldBridge();
    unreadableHide(bridge, 1);
    unreadableHide(bridge, 2, 1, false);
    assert.deepEqual(Array.from(bridge._snapshot(true).windows, w => w.hidden_by_aerogrid), [true, false]);
    bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 8 }] });
    assert.deepEqual(await drain(), [{ type: 'WindowHidden', window_id: 1, tx_gen: 8 }]);
});

test('unreadable user restore after reconnect revokes ownership before a new minimize', async () => {
    const { bridge, drain } = heldBridge();
    const user = unreadableHide(bridge, 1);
    const sibling = unreadableHide(bridge, 2);
    assert.deepEqual(Array.from(bridge._snapshot(true).windows, w => w.hidden_by_aerogrid), [true, true]);
    sibling.callbacks['notify::minimized'](); // Known duplicate retains restore authority.
    user.failNextRead();
    let signalError;
    try {
        user.win.unminimize();
    } catch (err) {
        signalError = err; // GJS reports callback failures but continues dispatching.
    }
    user.win.minimized = true;
    user.callbacks['notify::minimized']();
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 11 });
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 12 });
    assert.equal(user.win.minimized, true);
    assert.equal(sibling.win.minimized, false);
    assert.equal(signalError, undefined);
    assert.deepEqual(await drain(), [
        { type: 'WindowStateChanged', window_id: 1, is_minimized: true },
        { type: 'RestoreSummary', token: 11, restored: 1, failed: 0 },
        { type: 'RestoreSummary', token: 12, restored: 0, failed: 0 },
    ]);
});

for (const phase of ['hide', 'restore']) {
    for (const interrupted of [false, true]) {
        test(`unreadable first ${phase} echo with user override=${interrupted}`, async () => {
            const { bridge, drain } = heldBridge();
            const { win } = notifyingWindow(bridge, 1);
            let minimized = false;
            let unreadable = false;
            Object.defineProperty(win, 'minimized', {
                get() {
                    if (unreadable) {
                        unreadable = false;
                        throw new Error('unreadable first echo');
                    }
                    return minimized;
                },
                set(value) { minimized = value; },
            });
            const { minimize, unminimize } = win;
            const method = phase === 'hide' ? 'minimize' : 'unminimize';
            win[method] = () => {
                win[method] = phase === 'hide' ? minimize : unminimize;
                unreadable = true;
                win[method]();
                if (interrupted) {
                    if (phase === 'hide') unminimize();
                    minimize();
                }
            };
            bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 7 }] });
            for (const token of [8, 9]) bridge._handleDaemonMessage({ type: 'RestoreAll', token });
            assert.equal(win.minimized, interrupted);
            assert.equal(bridge._pendingMinimizeOps.size, 0);
            const frames = await drain();
            assert.deepEqual(frames.filter(f => f.type === 'WindowHidden'), phase === 'hide' && interrupted ?
                [] : [{ type: 'WindowHidden', window_id: 1, tx_gen: 7 }]);
            assert.deepEqual(frames.filter(f => f.type === 'RestoreSummary'), [
                { type: 'RestoreSummary', token: 8, restored: interrupted ? 0 : 1, failed: 0 },
                { type: 'RestoreSummary', token: 9, restored: 0, failed: 0 },
            ]);
            if (interrupted) {
                assert.deepEqual(frames.filter(f => f.type === 'WindowStateChanged').at(-1),
                    { type: 'WindowStateChanged', window_id: 1, is_minimized: true });
            }
        });
    }
}

test('nested readable duplicates preserve a reconnect-confirmed hide', async () => {
    const { bridge, drain } = heldBridge();
    const { win, callbacks } = unreadableHide(bridge, 1);
    assert.equal(bridge._snapshot(true).windows[0].hidden_by_aerogrid, true);
    const property = Object.getOwnPropertyDescriptor(win, 'minimized');
    Object.defineProperty(win, 'minimized', { get() {
        Object.defineProperty(win, 'minimized', property);
        callbacks['notify::minimized']();
        return true;
    } });
    callbacks['notify::minimized']();
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 12 });
    assert.equal(win.minimized, false);
    assert.deepEqual(await drain(), [{ type: 'RestoreSummary', token: 12, restored: 1, failed: 0 }]);
});

test('a nested user minimize supersedes an unreadable restore even with a pending echo', async () => {
    const { bridge, drain } = heldBridge();
    const { win, callbacks } = notifyingWindow(bridge, 1);
    win.minimize = () => { win.minimized = true; };
    bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 7 }] });
    assert.equal(bridge._pendingMinimizeOps.get(1), 1);
    Object.defineProperty(win, 'minimized', { configurable: true, get() {
        Object.defineProperty(win, 'minimized', { value: true, writable: true });
        callbacks['notify::minimized']();
        throw new Error('superseded restore');
    } });
    callbacks['notify::minimized']();
    assert.equal(bridge._pendingMinimizeOps.size, 0);
    assert.equal(bridge._recoverAllHiddenSync().restored, 0);
    assert.equal(win.minimized, true);
    assert.deepEqual(await drain(), [
        { type: 'WindowHidden', window_id: 1, tx_gen: 7 },
        { type: 'WindowStateChanged', window_id: 1, is_minimized: true },
    ]);
});

test('an unreadable reversal invalidates an observed hide despite an unreadable final state', async () => {
    const { bridge, drain } = heldBridge();
    const { win, callbacks } = notifyingWindow(bridge, 1);
    const minimize = win.minimize;
    win.minimize = () => {
        minimize();
        let reads = 0;
        Object.defineProperty(win, 'minimized', { get() {
            if (++reads <= 2) throw new Error('unreadable reversal');
            return true;
        } });
        callbacks['notify::minimized']();
    };
    bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 8 }] });
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 9 });
    assert.deepEqual(await drain(), [{ type: 'RestoreSummary', token: 9, restored: 0, failed: 0 }]);
});

test('a notification read cannot release a replacement registration or consume its echo', async () => {
    const { bridge, drain } = heldBridge();
    const { win, callbacks } = notifyingWindow(bridge, 1);
    bridge._hiddenByAerogrid.add(1);
    Object.defineProperty(win, 'minimized', { get() {
        callbacks.unmanaged();
        const replacement = notifyingWindow(bridge, 1);
        replacement.win.minimize = () => { replacement.win.minimized = true; };
        bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 8 }] });
        return false;
    } });
    callbacks['notify::minimized']();
    assert.equal(bridge._hiddenByAerogrid.has(1), true);
    assert.equal(bridge._pendingMinimizeOps.get(1), 1);
    assert.deepEqual(await drain(), [
        { type: 'WindowDestroyed', window_id: 1 },
        { type: 'WindowHidden', window_id: 1, tx_gen: 8 },
    ]);
});

test('an unreadable hide cannot block reconnect or a later sibling in a retry batch', async () => {
    const { bridge, drain } = heldBridge();
    const first = unreadableHide(bridge, 1, Infinity);
    notifyingWindow(bridge, 2);
    const snapshot = bridge._snapshot(true);
    assert.deepEqual(Array.from(snapshot.windows, w => [w.window_id, w.is_minimized, w.hidden_by_aerogrid]),
        [[1, true, false], [2, false, false]]);
    bridge._handleDaemonMessage({ type: 'HideAndFocus',
        hides: [1, 2].map(window_id => ({ window_id, tx_gen: 9 })),
        focus: { window_id: 1, focus_gen: 10 } });
    assert.deepEqual(await drain(), [{ type: 'WindowHidden', window_id: 2, tx_gen: 9 }]);
    first.readable();
    assert.equal(bridge._recoverAllHiddenSync().restored, 2);
});

test('unresolved hides arm disconnect recovery and disable isolates unreadable windows', () => {
    const { bridge } = heldBridge();
    bridge._grabbedActions.clear();
    const first = unreadableHide(bridge, 1, Infinity);
    const other = unreadableHide(bridge, 2);
    bridge._closeSocket();
    bridge._retryDisconnected();
    assert.equal(bridge._disconnectRestoreTimer, 3000);
    bridge.disable();
    first.readable();
    assert.equal(first.win.minimized, false);
    assert.equal(other.win.minimized, false);
});

test('a transient final state read failure cannot block a later recovery', () => {
    const { bridge } = heldBridge();
    const { win } = notifyingWindow(bridge, 1);
    const show = win.unminimize;
    bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 7 }] });
    win.unminimize = () => {
        Object.defineProperty(win, 'minimized', {
            configurable: true,
            get() {
                Object.defineProperty(win, 'minimized', { value: true, writable: true });
                throw new Error('transient state read');
            },
        });
        win.unminimize = show;
    };
    assert.equal(bridge._recoverAllHiddenSync().failed, 1);
    assert.equal(bridge._pendingMinimizeOps.size, 0);
    assert.equal(bridge._recoverAllHiddenSync().restored, 1);
    assert.equal(win.minimized, false);
});

test('a missing hide notification cannot consume an opposite external transition', async () => {
    const { bridge, drain } = heldBridge();
    const { win } = notifyingWindow(bridge, 1);
    const minimize = win.minimize;
    win.minimize = () => { win.minimized = true; };
    bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 8 }] });
    win.unminimize();
    minimize();
    bridge._recoverAllHiddenSync();
    assert.equal(win.minimized, true);
    assert.deepEqual((await drain()).map(f => f.type),
        ['WindowHidden', 'ExternalActivateWindowRequested', 'WindowStateChanged']);
});

test('hide batch skips later replacements while still hiding unchanged siblings', async () => {
    const { bridge, drain } = heldBridge();
    const first = notifyingWindow(bridge, 1);
    const second = notifyingWindow(bridge, 2);
    const third = notifyingWindow(bridge, 3);
    const focused = notifyingWindow(bridge, 4);
    const minimize = first.win.minimize;
    let replacement;
    first.win.minimize = () => {
        minimize();
        second.callbacks.unmanaged();
        replacement = notifyingWindow(bridge, 2).win;
        focused.callbacks.unmanaged();
        notifyingWindow(bridge, 4).win.activate = () => assert.fail('activated replacement');
    };
    bridge._handleDaemonMessage({ type: 'HideAndFocus',
        hides: [1, 2, 3].map(window_id => ({ window_id, tx_gen: 10 })),
        focus: { window_id: 4, focus_gen: 11 } });
    assert.equal(replacement.minimized, false);
    assert.equal(third.win.minimized, true);
    assert.deepEqual([...bridge._hiddenByAerogrid], [1, 3]);
    const frames = await drain();
    assert.deepEqual(frames.filter(f => f.type === 'WindowHidden').map(f => f.window_id), [1, 3]);
    assert.equal(frames.some(f => f.type === 'FocusApplied'), false);
});

test('show batch skips a later replacement registered by an earlier restore', async () => {
    const { bridge, drain } = heldBridge();
    const first = notifyingWindow(bridge, 1);
    const second = notifyingWindow(bridge, 2);
    const ops = [1, 2].map(window_id => ({ window_id, tx_gen: 12, is_native_fullscreen: true }));
    bridge._handleDaemonMessage({ type: 'HideAndFocus', hides: ops });
    const show = first.win.unminimize;
    first.win.unminimize = () => {
        show();
        second.callbacks.unmanaged();
        notifyingWindow(bridge, 2);
    };
    bridge._handleDaemonMessage({ type: 'ShowAndMove', ops });
    assert.deepEqual((await drain()).filter(f => f.type === 'FrameApplied').map(f => f.window_id), [1]);
});

test('show never acknowledges a retired registration after a native move or frame read', async () => {
    const { bridge, drain } = heldBridge();
    const reads = [];
    for (const id of [1, 2]) {
        const { win, callbacks } = notifyingWindow(bridge, id);
        const retire = () => {
            callbacks.unmanaged();
            notifyingWindow(bridge, id);
        };
        win.move_resize_frame = () => { if (id === 1) retire(); };
        win.get_frame_rect = () => {
            reads.push(id);
            retire();
            return { x: 0, y: 0, width: 300, height: 240 };
        };
    }
    bridge._handleDaemonMessage({ type: 'ShowAndMove',
        ops: [1, 2].map(window_id => ({ window_id, tx_gen: 13, target_rect: {} })) });
    assert.deepEqual(reads, [2]);
    assert.deepEqual(await drain(), [1, 2].map(window_id => ({ type: 'WindowDestroyed', window_id })));
});

test('hide only claims and acknowledges the registration that survived minimize', async () => {
    const { bridge, drain } = heldBridge();
    for (const id of [1, 2, 3, 4]) {
        const win = {
            minimized: false,
            minimize() {
                this.minimized = id !== 3;
                if (id === 4) {
                    bridge._onWindowMinimizedChanged(this, id);
                    return;
                }
                bridge._onWindowUnmanaged(id);
                // A fresh registration can even wrap the same native object.
                if (id === 2) bridge._trackedWindows.set(id, { win });
                if (id === 3) {
                    bridge._trackedWindows.set(id, { win: { minimized: true } });
                    bridge._hiddenByAerogrid.add(id);
                    bridge._incPendingMinimize(id);
                }
            },
        };
        bridge._trackedWindows.set(id, { win, signals: [] });
    }
    bridge._cmdHideAndFocus([1, 2, 3, 4].map(window_id => ({ window_id, tx_gen: 9 })), null);
    assert.deepEqual(await drain(), [
        { type: 'WindowDestroyed', window_id: 1 },
        { type: 'WindowDestroyed', window_id: 2 },
        { type: 'WindowDestroyed', window_id: 3 },
        { type: 'WindowHidden', window_id: 4, tx_gen: 9 },
    ]);
    assert.deepEqual([...bridge._hiddenByAerogrid], [3, 4]);
    assert.deepEqual([...bridge._pendingMinimizeOps], [[3, 1]]);
});

test('hide stops immediately if actor lookup or effect suppression retires the entry', async () => {
    const { bridge, drain } = heldBridge({
        skipNextEffect(actor) {
            assert.equal(actor.id, 2);
            bridge._onWindowUnmanaged(actor.id);
        },
    });
    for (const id of [1, 2]) {
        const win = {
            minimized: false,
            get_compositor_private() {
                if (id === 1) bridge._onWindowUnmanaged(id);
                return { id };
            },
            minimize() { assert.fail('minimized a retired window'); },
        };
        bridge._trackedWindows.set(id, { win, signals: [] });
        bridge._cmdHideAndFocus([{ window_id: id, tx_gen: 1 }], null);
    }
    assert.deepEqual(await drain(), [
        { type: 'WindowDestroyed', window_id: 1 },
        { type: 'WindowDestroyed', window_id: 2 },
    ]);
    assert.equal(bridge._pendingMinimizeOps.size, 0);
});

test('hide skips pending replacements and reports a native minimize during effect setup', async () => {
    const { bridge, drain } = heldBridge({
        skipNextEffect(actor) { if (actor.win) actor.win.minimized = true; },
    });
    const pending = mappingWindow(1, 360);
    pending.win.minimize = () => assert.fail('hid an unpublished replacement');
    bridge._onWindowCreated(pending.win, true);
    const win = { minimized: false, get_compositor_private: () => ({ win }) };
    bridge._trackedWindows.set(2, { win });
    bridge._cmdHideAndFocus([{ window_id: 1, tx_gen: 8 }, { window_id: 2, tx_gen: 9 }], null);
    assert.deepEqual(await drain(), [
        { type: 'WindowDestroyed', window_id: 1 },
        { type: 'WindowStateChanged', window_id: 2, is_minimized: true },
    ]);
    assert.equal(bridge._hiddenByAerogrid.size, 0);
    assert.equal(bridge._pendingMinimizeOps.size, 0);
    pending.callbacks['first-frame']();
    assert.equal((await drain()).at(-1).window.window_id, 1);
});

test('a delayed workspace hide, show and focus cannot claim a native minimize', () => {
    const { bridge } = heldBridge();
    bridge._pendingMinimizeOps = new Map();
    const win = {
        get_id: () => 42, minimized: true, get_frame_rect: () => ({}),
        minimize() { this.minimized = true; bridge._onWindowMinimizedChanged(this, 42); },
        unminimize() { this.minimized = false; bridge._onWindowMinimizedChanged(this, 42); },
        activate() { this.minimized = false; },
    };
    bridge._trackedWindows.set(42, { win });
    const op = { window_id: 42, tx_gen: 1, unhide: true, is_native_fullscreen: true };
    bridge._cmdHideAndFocus([op], op);
    assert.equal(bridge._snapshot(false).windows[0].hidden_by_aerogrid, false);
    bridge._cmdShowAndMove([op]);
    assert.equal(win.minimized, true);
    win.unminimize();
    bridge._cmdHideAndFocus([op], null);
    bridge._cmdHideAndFocus([op], null);
    assert.equal(bridge._snapshot(true).windows[0].hidden_by_aerogrid, true);
    const unminimize = win.unminimize;
    win.unminimize = () => {};
    bridge._cmdShowAndMove([op]);
    assert.equal(bridge._snapshot(false).windows[0].hidden_by_aerogrid, true);
    assert.equal(bridge._pendingMinimizeOps.size, 0);
    win.unminimize = unminimize;
    bridge._cmdShowAndMove([op]);
    assert.equal(win.minimized, false);
    win.minimize = () => {};
    bridge._cmdHideAndFocus([op], null);
    assert.equal(bridge._snapshot(false).windows[0].hidden_by_aerogrid, false);
    assert.equal(bridge._pendingMinimizeOps.size, 0);
});

test('a transient Mutter move failure does not retire a tracked window', async () => {
    const { bridge, drain } = heldBridge();
    const target = { x: 10, y: 20, width: 800, height: 600 };
    let attempts = 0;
    const win = {
        move_resize_frame() {
            if (++attempts === 1) throw new Error('transient move failure');
        },
        get_frame_rect: () => target,
    };
    bridge._firstFrameTimers = new Map();
    bridge._firstFrameSignals = new Map();
    bridge._pendingMinimizeOps = new Map();
    bridge._trackedWindows.set(42, { win, signals: [] });
    const op = { window_id: 42, target_rect: target };
    bridge._cmdShowAndMove([{ ...op, tx_gen: 1 }, { ...op, tx_gen: 2 }]);
    bridge._onWindowUnmanaged(42);
    assert.equal(attempts, 2);
    assert.deepEqual(await drain(), [
        { type: 'FrameApplied', window_id: 42, tx_gen: 2, observed_rect: target },
        { type: 'WindowDestroyed', window_id: 42 },
    ]);
});

test('failed unminimize retains recovery ownership; missing entries report destruction', async () => {
    const { bridge, drain } = heldBridge();
    bridge._pendingMinimizeOps = new Map();
    bridge._hiddenByAerogrid.add(42);
    bridge._trackedWindows.set(42, {
        win: { minimized: true, unminimize() { throw new Error('transient unminimize'); } },
    });
    bridge._cmdShowAndMove([{ window_id: 42, tx_gen: 1 }, { window_id: 43, tx_gen: 2 }]);
    bridge._cmdHideAndFocus([{ window_id: 44, tx_gen: 3 }], null);
    assert.ok(bridge._hiddenByAerogrid.has(42));
    assert.equal(bridge._pendingMinimizeOps.size, 0);
    const { win } = bridge._trackedWindows.get(42);
    win.unminimize = () => { win.minimized = false; };
    assert.equal(bridge._recoverAllHiddenSync().restored, 1);
    assert.equal(win.minimized, false);
    assert.deepEqual(await drain(), [
        { type: 'WindowDestroyed', window_id: 43 },
        { type: 'WindowDestroyed', window_id: 44 },
    ]);
});

test('RestoreAll reports only confirmed transitions and retries unresolved live hides', async () => {
    const { bridge, drain } = heldBridge();
    bridge._pendingMinimizeOps = new Map();
    bridge._firstFrameTimers = new Map();
    bridge._firstFrameSignals = new Map();
    function owned(id, unminimize) {
        const win = { id, minimized: true, unminimize };
        bridge._trackedWindows.set(id, { win, signals: [] });
        bridge._hiddenByAerogrid.add(id);
        return win;
    }
    function show() {
        this.minimized = false;
        bridge._onWindowMinimizedChanged(this, this.id);
    }
    const failed = owned(1, () => { throw new Error('live failure'); });
    const refused = owned(2, () => {});
    owned(3, () => {
        bridge._onWindowUnmanaged(3);
        throw new Error('destroyed');
    });
    owned(4, function () {
        show.call(this);
        throw new Error('visible despite exception');
    });
    owned(5, show);
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 70 });
    assert.deepEqual([...bridge._hiddenByAerogrid], [1, 2]);
    assert.equal(bridge._pendingMinimizeOps.size, 0);
    failed.unminimize = show;
    refused.unminimize = show;
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 71 });
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 72 });
    assert.equal(bridge._hiddenByAerogrid.size, 0);
    assert.deepEqual((await drain()).filter(m => m.type === 'RestoreSummary'), [
        { type: 'RestoreSummary', token: 70, restored: 2, failed: 2 },
        { type: 'RestoreSummary', token: 71, restored: 2, failed: 0 },
        { type: 'RestoreSummary', token: 72, restored: 0, failed: 0 },
    ]);
});

test('D-Bus retry releases already visible ownership without claiming a restore', () => {
    const { bridge } = heldBridge();
    bridge._setupDbusRecovery();
    bridge._pendingMinimizeOps = new Map();
    bridge._hiddenByAerogrid = new Set([1, 2, 3, 4]);
    bridge._trackedWindows.set(1, { win: {
        minimized: true,
        get_compositor_private() { this.minimized = false; },
    } });
    bridge._trackedWindows.set(2, { win: { minimized: false } });
    const refused = { minimized: true, unminimize() {} };
    bridge._trackedWindows.set(3, { win: refused });
    assert.throws(() => bridge._dbusExport.RecoverWindows(), /1 owned hides unresolved/);
    assert.deepEqual([...bridge._hiddenByAerogrid], [3]);
    refused.unminimize = () => { refused.minimized = false; };
    assert.equal(bridge._dbusExport.RecoverWindows(), 1);
    assert.equal(bridge._dbusExport.RecoverWindows(), 0);
});

test('recovery skips reentrantly released and replaced snapshot entries', async () => {
    const { bridge, drain } = heldBridge();
    bridge._pendingMinimizeOps = new Map();
    const native = { minimized: true };
    const replacement = { minimized: true, unminimize() { this.minimized = false; } };
    bridge._hiddenByAerogrid = new Set([1, 2, 3]);
    bridge._trackedWindows.set(1, { win: {
        minimized: true,
        unminimize() {
            this.minimized = false;
            bridge._onWindowMinimizedChanged(this, 1);
            native.minimized = false;
            bridge._onWindowMinimizedChanged(native, 2);
            native.minimized = true;
            bridge._onWindowMinimizedChanged(native, 2);
            bridge._trackedWindows.set(3, { win: replacement });
        },
    } });
    bridge._trackedWindows.set(2, { win: native });
    bridge._trackedWindows.set(3, { win: { minimized: true } });
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 73 });
    assert.equal(native.minimized, true);
    assert.equal(replacement.minimized, true);
    assert.deepEqual((await drain()).at(-1),
        { type: 'RestoreSummary', token: 73, restored: 1, failed: 1 });
    bridge._handleDaemonMessage({ type: 'RestoreAll', token: 74 });
    assert.equal(replacement.minimized, false);
    assert.deepEqual((await drain()).at(-1),
        { type: 'RestoreSummary', token: 74, restored: 1, failed: 0 });
});

test('unminimize notifying before throwing cannot undo a later user minimize', async () => {
    const { bridge, drain } = heldBridge();
    bridge._pendingMinimizeOps = new Map();
    bridge._hiddenByAerogrid.add(42);
    const win = {
        minimized: true,
        unminimize() {
            this.minimized = false;
            bridge._onWindowMinimizedChanged(this, 42);
            throw new Error('already visible');
        },
    };
    bridge._trackedWindows.set(42, { win });
    bridge._cmdShowAndMove([{ window_id: 42, tx_gen: 1 }]);
    win.minimized = true;
    bridge._onWindowMinimizedChanged(win, 42);
    bridge._recoverAllHiddenSync();
    assert.equal(win.minimized, true);
    assert.deepEqual(await drain(), [{ type: 'WindowStateChanged', window_id: 42, is_minimized: true }]);
});

test('overflow finishes partial drag start then reconciles once without another signal', async () => {
    const { bridge, layoutManager, signals, drain, step } = heldBridge();
    const win = { get_id: () => 42, get_frame_rect: () => ({ width: 30, height: 20 }) };
    signals['grab-op-begin'](null, win, 1);
    step(7);
    await setImmediate();
    signals['grab-op-end'](null, win, 1);
    signals['monitors-changed']();
    bridge._send({ type: 'WindowDestroyed', window_id: 42 });
    bridge._send({ type: 'BindingsResult', token: 0, ok: true });
    bridge._send({ type: 'TrayAction', action: 'AppSettings', token: 22 });
    bridge._send({ type: 'TrayAction', action: 'ExitModeToMain' });
    for (let i = 0; i < 1024; i++) {
        signals['accelerator-activated'](null, 7);
        assert.ok(bridge._writeQueue.length <= 256);
    }
    bridge._send({ type: 'CloseResult', token: 3, closed: true });
    layoutManager.monitors[0].width = 1200;
    bridge._trackedWindows.set(99, { win: { get_id: () => 99, get_title: () => 'café' } });
    const frames = await drain();
    assert.deepEqual(frames.map(f => f.type),
        ['UserDragStarted', 'BindingsResult', 'TrayAction', 'CloseResult', 'Hello']);
    const hello = frames.at(-1);
    assert.equal(hello.is_reconnect, false);
    assert.deepEqual(hello.windows.map(w => [w.window_id, w.title]), [[99, 'café']]);
    assert.equal(hello.monitors[0].rect.width, 1200);
    signals['workareas-changed']();
    assert.equal(bridge._writing, false);
    signals['grab-op-begin'](null, win, 1);
    signals['grab-op-end'](null, win, 1);
    const next = (await drain()).slice(frames.length);
    assert.deepEqual(next.map(f => f.type), ['UserDragStarted', 'UserDragEnded']);
    if (frames[0].gesture_id !== undefined) {
        assert.deepEqual(next.map(f => f.gesture_id), [2, 2]);
    }
});

test('one command batch cannot evict replies or reorder a modal exit', async () => {
    const { bridge, drain } = heldBridge();
    const commands = Array.from({ length: 280 }, (_, token) => ({ type: 'QueryPointer', token }));
    const batch = new TextEncoder().encode(commands.map(c => JSON.stringify(c) + '\n').join(''));
    let sent = false;
    const input = {
        async read_bytes_async() {
            if (sent) {
                return new Promise(() => {});
            }
            sent = true;
            return { get_size: () => batch.length, toArray: () => batch };
        },
    };
    bridge._connection.get_input_stream = () => input;
    bridge._readLoop(bridge._connection);
    await setImmediate();
    assert.equal(bridge._writeQueue.length, 255);
    for (let i = 0; i < 500; i++) {
        bridge._send({ type: 'TrayAction', action: 'ExitModeToMain' });
    }
    assert.equal(bridge._writeQueue.length, 256);
    const frames = await drain();
    assert.deepEqual(frames.filter(f => f.type === 'PointerPosition').map(f => f.token),
        commands.map(c => c.token));
    assert.deepEqual(frames[256], { type: 'TrayAction', action: 'ExitModeToMain' });
    assert.equal(frames[257].type, 'Hello', 'new RPCs must not starve recovery');
    assert.equal(frames.length, commands.length + 2);
});

test('oversized recovery fails the stream after the complete line and exit', async () => {
    const { bridge, signals, drain, retries } = heldBridge();
    bridge._send({ type: 'WindowDestroyed', window_id: 19 });
    bridge._send({ type: 'TrayAction', action: 'ExitModeToMain' });
    for (let i = 0; i < 300; i++) {
        signals['accelerator-activated'](null, 7);
    }
    bridge._trackedWindows.set(1, { win: { get_title: () => 'x'.repeat(MAX_LINE_BYTES) } });
    assert.deepEqual((await drain()).map(f => f.type), ['WindowDestroyed', 'TrayAction']);
    assert.equal(bridge._connection, null);
    assert.equal(bridge._disconnectRestoreTimer, 3000);
    assert.deepEqual(retries, [500]);
});

test('BoundedNdjsonReader handles chunked UTF-8 frames and CRLF', () => {
    const reader = new BoundedNdjsonReader(1024);
    const enc = new TextEncoder();
    const part1 = enc.encode('{"type":"Hello","n":1}\r\n{"type":"Pi');
    const part2 = enc.encode('ng","msg":"ok — ✓"}\n');

    const r1 = reader.pushChunk(part1);
    assert.equal(r1.ok, true);
    assert.deepEqual(r1.messages, [{ type: 'Hello', n: 1 }]);

    const r2 = reader.pushChunk(part2);
    assert.equal(r2.ok, true);
    assert.deepEqual(r2.messages, [{ type: 'Ping', msg: 'ok — ✓' }]);
});

test('BoundedNdjsonReader strictly rejects oversized frames before OOM (R1-C3)', () => {
    const reader = new BoundedNdjsonReader(64);
    const oversized = new Uint8Array(65).fill(0x61); // 'a' * 65 without newline
    const res = reader.pushChunk(oversized);
    assert.equal(res.ok, false);
    assert.match(res.error, /64 byte limit/);

    // Reader resets cleanly and accepts subsequent valid frames
    const next = reader.pushChunk(encodeNdjsonLine({ type: 'Ok' }, 64));
    assert.equal(next.ok, true);
    assert.deepEqual(next.messages, [{ type: 'Ok' }]);
});

test('BoundedNdjsonReader rejects invalid UTF-8 and non-object JSON', () => {
    const reader = new BoundedNdjsonReader(1024);
    const badUtf8 = new Uint8Array([0xff, 0xfe, 0x0a]);
    assert.equal(reader.pushChunk(badUtf8).ok, false);

    const arrFrame = new TextEncoder().encode('[1,2,3]\n');
    assert.equal(reader.pushChunk(arrFrame).ok, false);
    assert.equal(MAX_LINE_BYTES, 1024 * 1024);
});

test('safeUnmaximize handles GNOME 46-48, GNOME 49-51 partial tile, and null actor guard (R1-C4)', () => {
    // GNOME 49-51 with null compositor private MUST NOT call unmaximize (prevents Mutter SIGSEGV!)
    let called = false;
    const unrealized = {
        get_compositor_private: () => null,
        get_maximize_flags: () => 3,
        set_unmaximize_flags: () => {
            called = true;
        },
    };
    assert.equal(safeUnmaximize(unrealized), false);
    assert.equal(called, false);

    // GNOME 49-51 partial vertical edge-tile (flag = 2) uses `set_unmaximize_flags(2)`
    let seenFlags = 0;
    const gnome50 = {
        get_compositor_private: () => ({}),
        get_maximize_flags: () => 2,
        set_unmaximize_flags: (f) => {
            seenFlags = f;
        },
    };
    assert.equal(getMaximizeFlags(gnome50), 2);
    assert.equal(safeUnmaximize(gnome50), true);
    assert.equal(seenFlags, 2);

    // GNOME 46-48 exposes axis properties and requires unmaximize(flags).
    let legacyFlags = 0;
    const gnome46 = {
        get_compositor_private: () => ({}),
        get_maximized: () => { throw new Error('legacy getter should not be called'); },
        maximized_horizontally: true,
        maximized_vertically: false,
        unmaximize: (f) => {
            legacyFlags = f;
        },
    };
    assert.equal(getMaximizeFlags(gnome46), 1);
    assert.equal(safeUnmaximize(gnome46), true);
    assert.equal(legacyFlags, 1);
    gnome46.maximized_vertically = true;
    assert.equal(getMaximizeFlags(gnome46), 3);
});

test('getDefaultSeat prefers GNOME 51 stage.context.get_backend() over legacy Clutter backend', () => {
    const seat51 = { id: 'gnome51-seat' };
    const legacySeat = { id: 'legacy-seat' };
    const global51 = {
        stage: { context: { get_backend: () => ({ get_default_seat: () => seat51 }) } },
    };
    const clutter = {
        get_default_backend: () => ({ get_default_seat: () => legacySeat }),
    };
    assert.equal(getDefaultSeat(global51, clutter), seat51);
    assert.equal(getDefaultSeat({}, clutter), legacySeat);
});

test('BoundedNdjsonReader handles multi-byte UTF-8 split mid-character across chunks (R1-L5)', () => {
    const reader = new BoundedNdjsonReader(1024);
    const full = new TextEncoder().encode('{"type":"Title","t":"✓🚀"}\n');
    // Push 1 byte at a time so every multi-byte UTF-8 codepoint splits across chunk boundaries!
    const all = [];
    for (let i = 0; i < full.length; i++) {
        const res = reader.pushChunk(full.slice(i, i + 1));
        assert.equal(res.ok, true);
        all.push(...res.messages);
    }
    assert.deepEqual(all, [{ type: 'Title', t: '✓🚀' }]);
});

test('safeUnmaximize calls 0-arg unmaximize() on GNOME 49+ builds without get_maximized (R1-H6)', () => {
    let arity = -1;
    const gnome49ZeroArg = {
        get_compositor_private: () => ({}),
        maximized_horizontally: true,
        maximized_vertically: true,
        unmaximize(...args) {
            arity = args.length;
        },
    };
    assert.equal(safeUnmaximize(gnome49ZeroArg), true);
    assert.equal(arity, 0);
});

test('normalizeModalKeyval handles Shift+letter, CapsLock, and shifted ASCII punctuation (R1-C7)', () => {
    assert.equal(normalizeModalKeyval(0x0048, true), 0x0068); // 'H' -> 'h'
    assert.equal(normalizeModalKeyval(0x0048, false), 0x0068); // CapsLock 'H' -> 'h'
    assert.equal(normalizeModalKeyval(0x0021, true), 0x0031); // '!' -> '1'
    assert.equal(normalizeModalKeyval(0x003a, true), 0x003b); // ':' -> ';'
    assert.equal(normalizeModalKeyval(0x0031, false), 0x0031); // '1' unchanged
});

test('extractGnomeMonitors resolves connector names and extractGnomeWindowSnapshot maps types (R1-M5, R1-L5)', () => {
    const globalObj = {
        workspace_manager: {
            get_workspace_by_index: () => ({
                get_work_area_for_monitor: (i) => ({ x: i * 1920, y: 32, width: 1920, height: 1048 }),
            }),
        },
        stage: {
            context: {
                get_backend: () => ({
                    get_monitor_manager: () => ({
                        get_display_name: (i) => (i === 1 ? 'DP-1' : null),
                    }),
                }),
            },
        },
    };
    const layoutManager = {
        primaryIndex: 0,
        monitors: [
            { x: 0, y: 0, width: 1920, height: 1080, connector: 'eDP-1', geometry_scale: 2 },
            { x: 1920, y: 0, width: 2560, height: 1440, geometry_scale: 1 },
            { x: 4480, y: 0, width: 1920, height: 1080, geometry_scale: 1 },
        ],
    };
    const mons = extractGnomeMonitors(globalObj, layoutManager);
    assert.equal(mons[0].name, 'eDP-1');
    assert.equal(mons[1].name, 'DP-1');
    assert.equal(mons[2].name, 'monitor-2');

    const snap = extractGnomeWindowSnapshot(
        {
            get_id: () => 42,
            get_pid: () => 999,
            get_wm_class: () => 'Firefox',
            get_wm_class_instance: () => 'Navigator',
            get_title: () => 'Picture-in-Picture',
            get_window_type: () => 11, // tooltip
            get_role: () => 'PictureInPicture',
            is_above: () => true,
            get_frame_rect: () => ({ x: 10, y: 20, width: 480, height: 270 }),
        },
        {}
    );
    assert.equal(snap.window_type, 'tooltip');
    assert.equal(snap.wm_role, 'PictureInPicture');
    assert.equal(snap.is_above, true);
});

for (const queuedRestore of [false, true]) {
    test(`D-Bus fences a decoded hide with RestoreAll queued=${queuedRestore}`, async () => {
        const { bridge, retries } = heldBridge();
        bridge._setupDbusRecovery();
        let hides = 0;
        const win = {
            minimized: false,
            minimize() { hides++; this.minimized = true; },
            unminimize() { this.minimized = false; },
        };
        bridge._trackedWindows.set(1, { win });
        // Hold the first write and fill all waiting reply slots. The decoder
        // now has the hide, but the reader cannot dispatch it yet.
        const commands = Array.from({ length: 256 }, (_, token) => ({ type: 'QueryPointer', token }));
        commands.push({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 9 }] });
        if (queuedRestore) commands.push({ type: 'RestoreAll', token: 7 });
        const bytes = new TextEncoder().encode(commands.map(m => JSON.stringify(m) + '\n').join(''));
        const conn = bridge._connection;
        bridge._daemonPid = 42;
        let read = false;
        conn.get_input_stream = () => ({
            async read_bytes_async() {
                if (read) return null;
                read = true;
                return { get_size: () => bytes.length, toArray: () => bytes };
            },
        });
        const loop = bridge._readLoop(conn);
        await setImmediate();
        assert.equal(typeof bridge._resumeReader, 'function');
        // A delivered-after-timeout request from a predecessor must leave
        // this reader and its backpressure state alone.
        assert.throws(() => bridge._dbusExport.FenceAndRecoverWindows(41), /different daemon/);
        assert.equal(bridge._connection, conn);
        assert.equal(bridge._dbusExport.FenceAndRecoverWindows(42), 0);
        assert.equal(bridge._connection, null);
        await loop;
        assert.equal(hides, 0);
        assert.equal(win.minimized, false);
        assert.equal(bridge._hiddenByAerogrid.size, 0);
        assert.deepEqual(retries, [500]);
    });
}

test('D-Bus cannot certify a partially dispatched command', async () => {
    const { bridge } = heldBridge();
    bridge._setupDbusRecovery();
    const conn = bridge._connection;
    bridge._daemonPid = 42;
    const recover = () => bridge._dbusExport.FenceAndRecoverWindows(42);
    const win = {
        minimized: false,
        minimize() {
            assert.throws(recover, /not quiescent/);
            this.minimized = true;
        },
        unminimize() { this.minimized = false; },
    };
    bridge._trackedWindows.set(1, { win });
    const bytes = encodeNdjsonLine({ type: 'HideAndFocus', hides: [{ window_id: 1, tx_gen: 9 }] });
    let finish;
    conn.get_input_stream = () => ({
        async read_bytes_async() {
            if (win.minimized) return new Promise(resolve => { finish = resolve; });
            return { get_size: () => bytes.length, toArray: () => bytes };
        },
    });
    const loop = bridge._readLoop(conn);
    await setImmediate();
    assert.equal(win.minimized, true);
    assert.equal(recover(), 1);
    finish(null);
    await loop;
    assert.equal(win.minimized, false);
    assert.equal(bridge._hiddenByAerogrid.size, 0);
});

test('recovery retires a pending Gio connect and protects disconnected successor ownership', async () => {
    let complete;
    const { bridge } = heldBridge({}, {
        SocketClient: class {
            connect_async() { return new Promise(resolve => { complete = resolve; }); }
        },
        UnixSocketAddress: class {},
    });
    bridge._closeSocket();
    bridge._resolveSocketPath = () => '/unused';
    bridge._setupDbusRecovery();
    const pending = bridge._connectToDaemon({ cancel() {} });
    assert.equal(bridge._dbusExport.FenceAndRecoverWindows(42), 0);
    let closed = false;
    const conn = {
        close() { closed = true; },
        get_socket: () => ({ get_credentials: () => ({ get_unix_pid: () => 43 }) }),
        get_input_stream: () => ({ read_bytes_async: async () => null }),
        get_output_stream: () => ({ write_bytes_async: async bytes => bytes.length }),
    };
    complete(conn);
    await pending;
    assert.equal(closed, true);
    assert.equal(bridge._connection, null);
    assert.equal(bridge._disconnectRestoreTimer, 0);

    const next = bridge._connectToDaemon({ cancel() {} });
    complete({ ...conn });
    await next;
    await setImmediate();
    assert.equal(bridge._connection, null);
    let nested;
    const win = {
        minimized: true,
        unminimize() {
            try {
                bridge._dbusExport.FenceAndRecoverWindows(43);
            } catch (err) {
                nested = err.message;
            }
            this.minimized = false;
        },
    };
    bridge._trackedWindows.set(1, { win });
    bridge._hiddenByAerogrid.add(1);
    assert.throws(() => bridge._dbusExport.FenceAndRecoverWindows(42), /different daemon/);
    assert.equal(win.minimized, true);
    assert.equal(bridge._dbusExport.FenceAndRecoverWindows(43), 1);
    assert.match(nested, /not quiescent/);
    assert.equal(win.minimized, false);
});

function trayFixture() {
    class Menu {
        items = [];
        removeAll() { this.items = []; }
        addMenuItem(item) { this.items.push(item); }
    }
    class Item {
        sensitive = true;
        constructor(label) { this.label = label; }
        setSensitive(enabled) { this.sensitive = enabled; }
        connect(signal, handler) { this[signal] = handler; }
    }
    const { bridge, drain } = heldBridge({}, {}, {
        PopupMenuItem: Item, PopupSeparatorMenuItem: Item,
        PopupSubMenuMenuItem: class extends Item { menu = new Menu(); },
    });
    const menu = new Menu();
    bridge._indicator = { menu };
    bridge._panelLabel = { set_text() {} };
    const update = (counts, extra = {}) => bridge._handleDaemonMessage({
        type: 'UpdateTrayState',
        state: { active_workspace: '1', enabled: true, workspaces: ['1', 'E', 'Z'],
            workspace_window_counts: counts, ...extra },
    });
    return { menu, update, drain };
}

test('GNOME tray keeps WAL failure cause and exact sequence and plan within 56 characters', () => {
    const { menu, update } = trayFixture();
    const warning = text => {
        update([], { wal_warning: text });
        assert.equal(menu.items[0].sensitive, false);
        const label = menu.items[0].label;
        assert.ok(Array.from(label).length <= 56);
        return label;
    };
    assert.equal(warning('WAL commit failed (plan=7, wal_seq=4): File exists (os error 17)'),
        'WAL #4: EEXIST P7');
    assert.equal(warning('WAL commit failed (plan=5, wal_seq=2): WAL commit exceeded bounded timeout (50ms)'),
        'WAL #2: timeout P5');
    const max = '18446744073709551615';
    assert.equal(warning(`WAL commit failed (plan=${max}, wal_seq=${max}): WAL commit exceeded bounded timeout (50ms)`),
        `WAL #${max}: timeout P${max}`);
    assert.equal(warning('WAL commit failed (plan=7, wal_seq=4): File exists (os error 170)'),
        'WAL Warning: WAL commit failed (plan=7, wal_seq=4): Fil…');
    assert.equal(warning('other\nerror (os error 17)'), 'WAL Warning: other error (os error 17)');
});

test('GNOME tray groups workspace counts and retains legacy state and mode escape', async () => {
    const { menu, update, drain } = trayFixture();
    update([0, 2, 1]);
    assert.deepEqual(menu.items.slice(0, 3).map(item => item.label),
        ['  E    2 windows', '  Z    1 window', 'Empty Workspaces']);
    const empty = menu.items[2].menu.items;
    assert.deepEqual(empty.map(item => item.label), ['• 1']);
    menu.items[0].activate();
    empty[0].activate();
    for (const counts of [undefined, null, {}, [1], [0, 1, -1], [0, '2', 0], [0, 2.5, 0]]) {
        update(counts);
        assert.deepEqual(menu.items.slice(0, 3).map(item => item.label), ['• 1', '  E', '  Z']);
    }
    for (const extra of [{ enabled: false }, { read_only: true }]) {
        update([0, 2, 0], extra);
        assert.equal(menu.items[0].sensitive, false);
        assert.equal(menu.items[1].menu.items[0].sensitive, false);
        assert.equal(menu.items.find(item => item.label === 'Reload Config'), undefined);
    }
    update([0, 0, 0], { active_mode: 'service', read_only: true });
    assert.equal(menu.items[0].sensitive, true);
    assert.equal(menu.items[1].menu.items.length, 3);
    menu.items[0].activate();
    assert.deepEqual(await drain(), [
        { type: 'TrayAction', action: 'SwitchWorkspace', workspace: 'E' },
        { type: 'TrayAction', action: 'SwitchWorkspace', workspace: '1' },
        { type: 'TrayAction', action: 'ExitModeToMain' },
    ]);
});

test('Shell groups local icons and falls back on stale IDs, with guarded editor actions', async () => {
    class Item {
        children = [];
        constructor(label) { this.label = label; }
        setSensitive(value) { this.sensitive = value; }
        connect(_signal, fn) { this.activate = fn; }
        add_child(child) { this.children.push(child); }
    }
    const { bridge, drain } = heldBridge({}, {}, {
        PopupMenuItem: Item, PopupSeparatorMenuItem: Item,
        PopupSubMenuMenuItem: class extends Item {
            menu = { addMenuItem: child => this.children.push(child) };
        },
    }, {
        Clutter: { ActorAlign: { END: 2, CENTER: 3 } },
        Shell: { WindowTracker: { get_default: () => ({ get_window_app: win => win.app }) } },
        St: { BoxLayout: Item, Button: Item, Label: class { constructor({ text }) { this.text = text; } } },
    });
    const app = name => ({
        is_window_backed: () => false, get_icon: () => ({}), get_name: () => name, create_icon_texture: size => ({ size }),
    });
    const chrome = app('Chrome');
    for (const [id, current] of [[1, chrome], [2, chrome], [3, app('Sublime Text')]])
        bridge._trackedWindows.set(id, { win: { app: current } });
    let rows;
    bridge._indicator = { menu: { close() {}, removeAll() { rows = []; }, addMenuItem(row) { rows.push(row); } } };
    bridge._panelLabel = { set_text() {} };
    const draw = extra => bridge._rebuildTrayMenu({
        workspaces: ['E'], workspace_window_counts: [3], workspace_window_ids: [[1, 2, 3]],
        enabled: true, config_editor: true, ...extra,
    });
    draw({});
    assert.equal(rows[0].label, '  E');
    assert.deepEqual(rows[0].children[0].children.map(x => x.text || x.accessible_name),
        ['Chrome', '2', 'Sublime Text']);
    const edit = () => rows.find(item => item.label === 'Settings…');
    const appRules = () => rows.find(item => item.label === 'App Rules…');
    assert.equal(rows.find(item => item.label === 'Open in Editor'), undefined);
    assert.equal(rows.find(item => item.label === 'Reload Config'), undefined);
    edit().activate();
    appRules().activate();
    for (const state of [{ read_only: true }, { enabled: false }]) {
        draw(state);
        assert.equal(edit().sensitive, !state.read_only);
        assert.equal(appRules().sensitive, !state.read_only);
        edit().activate();
        appRules().activate();
    }
    const fields = { workspace_labels: { E: 'Editors' }, workspace_window_tokens: [[0, 72, 0]] };
    draw(fields);
    assert.equal(rows[0].label, '  [E] Editors');
    rows[0].activate();
    rows[0].children[0].children[0].activate();
    assert.equal(rows.find(item => item.label?.startsWith('Applications on ')), undefined);
    chrome.get_icon = () => null;
    draw({ workspace_window_tokens: [[72, 0, 0]] });
    assert.equal(rows[0].label, '  E    3 windows');
    chrome.get_icon = () => ({});
    const ids = Array.from({ length: 7 }, (_, i) => i + 10);
    for (const id of ids) bridge._trackedWindows.set(id, { win: { app: app(`App ${id}`) } });
    draw({ workspace_window_counts: [7], workspace_window_ids: [ids],
        workspace_window_tokens: [ids.map(id => id + 100)] });
    assert.equal(rows[0].label, '  E    7 windows');
    assert.equal(rows.find(item => item.label?.startsWith('Applications on ')), undefined);
    for (const ids of [null, [[1, 1, 3]], [[1, 2, 4]], [[1, 2]], [[1, 2, 3], []]]) {
        draw({ workspace_window_ids: ids, config_editor: false });
        assert.equal(rows[0].label, '  E    3 windows');
        assert.equal(edit(), undefined);
        assert.equal(appRules(), undefined);
    }
    assert.deepEqual(await drain(), [
        { type: 'TrayAction', action: 'EditConfig' },
        { type: 'TrayAction', action: 'OpenAppRules' },
        { type: 'TrayAction', action: 'EditConfig' },
        { type: 'TrayAction', action: 'OpenAppRules' },
        { type: 'TrayAction', action: 'SwitchWorkspace', workspace: 'E' },
        { type: 'TrayAction', action: 'AppSettings', token: 72 },
    ]);
});
