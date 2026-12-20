import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {runInNewContext} from 'node:vm';
import {toPlainRect} from '../../../bridges/gnome-shell/compat.js';

// Drive the installed-copy hooks through actual bridge handlers, including
// synchronous Mutter notify between command receipt and immediate readback.
test('GNOME re-hide evidence survives refresh, renewal, pressure and I/O errors', () => {
    const source = readFileSync(new URL('../../../bridges/gnome-shell/extension.js', import.meta.url), 'utf8');
    const shim = new URL('rehide-trace.js', import.meta.url);
    const global = {};
    const Main = {sessionMode: {isLocked: false}};
    const Bridge = runInNewContext(
        source.slice(source.indexOf('const BRIDGE_DBUS_PATH')).replace('export default ', '') +
        '\n' + readFileSync(shim, 'utf8') + '\nAeroGridGnomeBridge',
        {Extension: class {}, global, Main, toPlainRect, GLib: {get_monotonic_time: () => 42}});
    const bridge = new Bridge();
    const win = {
        title: 'private',
        minimized: false,
        minimize() {
            this.minimized = true;
            bridge._onWindowMinimizedChanged(this, 17);
        },
        unminimize() {
            this.minimized = false;
            bridge._onWindowMinimizedChanged(this, 17);
        },
        get_frame_rect() { return {x: 0, y: 0, width: 100, height: 100}; },
    };
    Object.assign(bridge, {
        _connection: {}, _trackedWindows: new Map([[17, {win}]]),
        _hiddenByAerospace: new Set(), _pendingMinimizeOps: new Map(),
        _writeQueue: [], _rebuildTrayMenu() {},
    });
    bridge._send({type: 'Hello', is_reconnect: true});
    bridge._send({type: 'Hello', is_reconnect: false});
    const hide = {type: 'HideAndFocus', hides: [{window_id: 17, tx_gen: 7}]};
    bridge._handleDaemonMessage(hide);
    assert.equal(win.minimized, true);
    const trace = global.aeroGridRehide;
    assert.ok(trace, 'missing bridge evidence');
    const events = trace.events;
    assert.deepEqual(Array.from(events, e => e.kind),
        ['hello', 'hello', 'hide', 'notify', 'hidden-attempt', 'hide-result']);
    assert.ok(events.every(e => e.stream === 1));
    assert.equal(events[2].minimized, false);
    assert.equal(events[3].minimized, true);
    assert.equal(events[5].tx, 7);
    assert.equal(events[5].owned, true);
    bridge._handleDaemonMessage({type: 'ShowAndMove', ops: [
        {window_id: 17, unhide: true, tx_gen: 6, is_native_fullscreen: true},
    ]});
    assert.equal(events[6].kind, 'show');
    assert.equal(events[6].tx, 6);
    assert.equal(events[6].unhide, true);
    assert.equal(events[8].kind, 'frame-attempt');
    assert.equal(events.at(-1).minimized, false);
    assert.equal(events.at(-1).owned, false);
    bridge._connection = {};
    Main.sessionMode.isLocked = true;
    bridge._send({type: 'Hello', is_reconnect: true});
    for (let i = 0; i < 100; i++)
        bridge._handleDaemonMessage(hide);
    bridge._handleDaemonMessage({type: 'UpdateTrayState', state: {
        wal_warning: 'WAL commit failed (plan=11, wal_seq=6): WAL commit exceeded bounded timeout (50ms) private',
    }});
    const last = events.at(-1);
    assert.equal(last.warning, 'timeout');
    assert.equal(last.wal, 6);
    assert.equal(last.stream, 2);
    assert.equal(last.locked, true);
    assert.equal(events.length, 96);
    assert.equal(trace.dropped, last.order - events.length);
    assert.equal(trace.reconnect.stream, 2);
    assert.ok(!JSON.stringify(trace).includes('private'));
    assert.ok(JSON.stringify(trace).length < 65536);
    const flush = readFileSync(new URL('flush-rehide-trace.js', import.meta.url), 'utf8');
    const GLib = {
        get_monotonic_time: () => 43, get_user_runtime_dir: () => '/private',
        build_filenamev: parts => parts.join('/'),
        file_set_contents() { throw new Error('disk full'); },
    };
    const context = {global, Main, GLib, seq: 100};
    runInNewContext(flush, context);
    let snapshot;
    GLib.file_set_contents = (_, body) => { snapshot = JSON.parse(body); };
    runInNewContext(flush, context);
    assert.equal(snapshot.observerSeq, 100);
    assert.equal(snapshot.order, last.order);
    assert.equal(snapshot.events.at(-1).warning, 'timeout');
    assert.ok(!JSON.stringify(snapshot).includes('private'));
    trace.errors++;
    runInNewContext(flush, context);
    assert.equal(snapshot.errors, trace.errors);
    win.minimized = false;
    win.minimize = () => { throw new Error('private'); };
    assert.throws(() => bridge._handleDaemonMessage(hide), /private/);
    assert.equal(events.at(-1).kind, 'hide-error');
    assert.ok(!JSON.stringify(trace).includes('private'));
});
