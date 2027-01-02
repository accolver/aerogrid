import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {runInNewContext} from 'node:vm';
import {toPlainRect} from '../../../bridges/gnome-shell/compat.js';

test('GNOME observer publishes exact u64 WAL sequences with the matching frame', () => {
    const source = readFileSync(new URL('observer.js', import.meta.url), 'utf8');
    const files = new Map();
    const GLib = {
        getenv: key => key === 'AEROGRID_GNOME_WAL_COLLISION' ? '1' : null,
        get_user_runtime_dir: () => '/private', build_filenamev: parts => parts.at(-1),
        file_set_contents: (file, body) => files.set(file, JSON.parse(body)),
        timeout_add: (_priority, _interval, callback) => callback,
    };
    const ws = {get_work_area_for_monitor: () => ({x: 0, y: 0, width: 800, height: 600})};
    const global = {workspace_manager: {get_workspace_by_index: () => ws}, get_window_actors: () => []};
    const label = {};
    const menu = {_getMenuItems: () => [{label}]};
    const Main = {panel: {statusArea: {aerogrid: {menu}}}, overview: {visible: false},
        layoutManager: {primaryIndex: 0, monitors: [ws.get_work_area_for_monitor()]}};
    const Observer = runInNewContext(
        source.replace(/^import .*$/gm, '').replace('export default ', '') + '\nObserver',
        {Extension: class {}, GLib, Main, global});
    const observer = new Observer();
    observer.enable();
    const max = '18446744073709551615';
    for (const [cause, collision, timeout] of [['EEXIST', max, null], ['timeout', null, max]]) {
        label.text = `WAL #${max}: ${cause} P7`;
        observer.timer();
        assert.deepEqual(files.get('wal-warning.json'), {seq: files.get('frames.json').seq, collision, timeout});
    }
});

test('Qt adoption separates requests, synchronous geometry and immediate replies from re-hide evidence', () => {
    const source = readFileSync(new URL('../../../bridges/gnome-shell/extension.js', import.meta.url), 'utf8');
    const shim = readFileSync(new URL('rehide-trace.js', import.meta.url), 'utf8');
    const flush = readFileSync(new URL('flush-rehide-trace.js', import.meta.url), 'utf8');
    const global = {get_pointer: () => [0, 0, 0], get_current_time: () => 1};
    const Main = {sessionMode: {isLocked: false}};
    const files = new Map();
    const GLib = {
        getenv: () => 'qt', get_monotonic_time: () => 42, get_user_runtime_dir: () => '/private',
        build_filenamev: parts => parts.at(-1),
        file_set_contents: (file, body) => files.set(file, JSON.parse(body)),
    };
    const Bridge = runInNewContext(
        source.slice(source.indexOf('const BRIDGE_DBUS_PATH')).replace('export default ', '') +
        '\n' + shim + '\nAeroGridGnomeBridge',
        {Extension: class {}, global, Main, toPlainRect, GLib, safeUnmaximize() {},
            Clutter: {ModifierType: {BUTTON1_MASK: 1}}});
    const bridge = new Bridge();
    const win = {
        get_id: () => 17,
        activate() {},
        move_resize_frame() { bridge._emitGeometryObserved(this); },
        get_frame_rect: () => ({x: 460, y: 48, width: 628, height: 752}),
    };
    Object.assign(bridge, {
        _connection: {}, _trackedWindows: new Map([[17, {win}]]),
        _hiddenByAerogrid: new Set(), _pendingMinimizeOps: new Map(), _writeQueue: [],
        _pinWindowToWorkspace0() {}, _rebuildTrayMenu() {},
    });
    bridge._handleDaemonMessage({type: 'UpdateTrayState', state: {
        wal_warning: 'WAL commit failed (plan=11, wal_seq=6): private (os error 17)',
    }});
    bridge._handleDaemonMessage({type: 'ShowAndMove', ops: [{window_id: 17, tx_gen: 7,
        target_rect: {x: -8, y: 40, width: 628, height: 752, title: 'private'}}]});
    bridge._send({type: 'WindowFocused', window_id: 17});
    const context = {global, Main, GLib, seq: 7};
    runInNewContext(flush, context);
    const sample = files.get('adoption-live.json');
    assert.ok(sample, 'missing Qt adoption evidence');
    assert.deepEqual(sample.events.map(e => [e.kind, e.order, e.tx, e.rect]), [
        ['target', 1, 7, [-8, 40, 628, 752]],
        ['geometry', 2, undefined, [460, 48, 628, 752]],
        ['readback', 3, 7, [460, 48, 628, 752]],
        ['focus-notify', 4, undefined, undefined],
    ]);
    assert.ok(sample.events.every(e => e.id === 17 && e.stream === 1));
    assert.ok(!JSON.stringify(sample).includes('private'));
    const save = GLib.file_set_contents;
    GLib.file_set_contents = () => { throw new Error('private'); };
    context.seq++;
    runInNewContext(flush, context);
    GLib.file_set_contents = save;
    context.seq++;
    runInNewContext(flush, context);
    assert.equal(files.get('adoption-live.json').observerSeq, 9);
    assert.equal(files.get('adoption-live.json').flushErrors, 1);
    bridge._send({type: 'WindowCreated', window: {window_id: 21, title: 'private', frame: win.get_frame_rect()}});
    bridge._send({type: 'WindowDestroyed', window_id: 21});
    for (const id of [17, null])
        bridge._handleDaemonMessage({type: 'HideAndFocus', hides: [], focus: {window_id: id, focus_gen: 2}});
    bridge._send({type: 'WindowFocused', window_id: null});
    bridge._send({type: 'FocusApplied', window_id: null, focus_gen: 'private'});
    runInNewContext(flush, context);
    const lifecycle = files.get('adoption-live.json');
    assert.deepEqual(lifecycle.events.slice(4).map(e => [e.kind, e.id, e.focus]), [
        ['created', 21, undefined], ['destroyed', 21, undefined],
        ['focus', 17, 2], ['focus-attempt', 17, 2],
        ['focus', undefined, 2], ['focus-attempt', undefined, 2],
        ['focus-notify', undefined, undefined],
    ]);
    assert.ok(!JSON.stringify(lifecycle).includes('private'));
    for (let i = 0; i < 100; i++)
        bridge._emitGeometryObserved(win);
    bridge._send({type: 'WindowGeometryObserved', window_id: 17, rect: {x: 'private'}});
    runInNewContext(flush, context);
    const full = files.get('adoption-live.json');
    assert.equal(full.events.length, 64);
    assert.equal(full.dropped, 47);
    assert.equal(full.errors, 2);
    assert.equal(full.bridgeOrder, files.get('rehide-live.json').order);
    assert.ok(!JSON.stringify(full).includes('private'));
    assert.equal(files.get('rehide-live.json').warning.warning, 'collision');
    assert.equal(files.get('rehide-live.json').dropped, 0);

    // The observer must not trigger another Mutter notification while tracing
    // an already assembled lifecycle or geometry message.
    let reads = 0;
    Object.defineProperty(win, 'minimized', {get() {
        reads++;
        throw new Error('unreadable minimized state');
    }});
    const rect = win.get_frame_rect();
    bridge._send({type: 'WindowCreated', window: {window_id: 17, frame: rect}});
    bridge._send({type: 'WindowGeometryObserved', window_id: 17, rect});
    bridge._send({type: 'WindowDestroyed', window_id: 17});
    runInNewContext(flush, context);
    assert.equal(reads, 0);
    const observed = files.get('adoption-live.json');
    assert.deepEqual(observed.events.slice(-3).map(e => e.kind), ['created', 'geometry', 'destroyed']);
    assert.equal(observed.errors, full.errors);
    assert.equal(observed.bridgeOrder, full.bridgeOrder);
});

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
        _hiddenByAerogrid: new Set(), _pendingMinimizeOps: new Map(),
        _writeQueue: [], _rebuildTrayMenu() {},
    });
    bridge._send({type: 'Hello', is_reconnect: true});
    bridge._send({type: 'Hello', is_reconnect: false});
    const hide = {type: 'HideAndFocus', hides: [{window_id: 17, tx_gen: 7}]};
    bridge._handleDaemonMessage(hide);
    assert.equal(win.minimized, true);
    const trace = global.aeroGridRehide;
    assert.equal(global.aeroGridAdoption, undefined);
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
