import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext } from 'node:vm';
import { toPlainRect } from '../../../bridges/gnome-shell/compat.js';

// Evaluate the installed handlers' source, substituting only compositor signals and I/O.
function source(file, start, end) {
    const text = readFileSync(new URL(`../../../bridges/${file}`, import.meta.url), 'utf8');
    const from = text.indexOf(start);
    const to = text.indexOf(end, from);
    assert.ok(from >= 0 && to > from);
    return text.slice(from, to);
}

test('Mutter latches MOD1 at move start only and pairs each drop once', () => {
    const methods = source('gnome-shell/extension.js', '    _connectGlobalSignals() {', '    _adoptExistingWindows() {');
    let mask = 0;
    const handlers = {};
    const frames = [];
    const Bridge = runInNewContext(`(class { ${methods} })`, {
        global: { get_pointer: () => [81, 14, mask] }, Main: {}, toPlainRect,
        Meta: { GrabOp: { MOVING: 1, MOVING_UNCONSTRAINED: 2, RESIZING_E: 3 } },
        Clutter: { ModifierType: { MOD1_MASK: 8 } },
    });
    const bridge = new Bridge();
    bridge._connectSignal = (_, name, handler) => { handlers[name] = handler; };
    bridge._send = frame => frames.push(frame);
    bridge._connectGlobalSignals();
    const rect = { x: 0, y: 5, width: 600, height: 400 };
    const win = { get_id: () => 42, get_frame_rect: () => rect };
    for (const [op, mods] of [[1, 8], [1, 0], [2, 8], [3, 8], [1, 128]]) {
        mask = mods;
        handlers['grab-op-begin'](null, win, op);
        mask ^= 8;
        rect.x += 10;
        handlers['grab-op-end'](null, win, op);
        handlers['grab-op-end'](null, win, op);
    }
    assert.deepEqual(frames.map(f => f.gesture_id), [1,1,2,2,3,3,4,4,5,5]);
    assert.deepEqual(frames.filter(f => f.type === 'UserDragStarted').map(f => f.alt_move_start?.x), [0, undefined, 20, undefined, undefined]);
    assert.deepEqual(frames.filter(f => f.type === 'UserDragEnded').map(f => f.final_rect.x), [10,20,30,40,50]);
});

function loadKWinFunctions(context, names) {
    const qml = readFileSync(new URL('../../../bridges/kwin-plasma6/contents/ui/main.qml', import.meta.url), 'utf8');
    for (const name of ['isModalOverlayWindow', 'isInternalOverlay', 'trackWindow', ...names]) {
        const fn = qml.match(new RegExp(`^    function ${name}\\([^)]*\\) \\{[\\s\\S]*?^    \\}`, 'm'));
        assert.ok(fn, name);
        context.root[name] = runInNewContext(`(${fn[0]})`, context);
    }
}

test('KWin pairs across windows without inferring modifiers', () => {
    const frames = [];
    const root = { trackedWindows: {}, windowSignals: {}, lifetime: { live: true },
        gestureSerial: 0, queueEvent: f => frames.push(f), roundRect: r => r };
    loadKWinFunctions({root}, []);
    for (const internalId of ['a', 'b']) {
        const win = { internalId, frameGeometry: { x: 12 } };
        for (const name of ['frameGeometryChanged', 'captionChanged', 'fullScreenChanged', 'minimizedChanged', 'interactiveMoveResizeStarted', 'interactiveMoveResizeFinished']) {
            win[name] = { connect(fn) { this.emit = fn; } };
        }
        root.trackWindow(win, false);
        win.move = internalId === 'a';
        win.resize = !win.move;
        win.interactiveMoveResizeStarted.emit();
        win.move = win.resize = false;
        win.interactiveMoveResizeFinished.emit();
        win.interactiveMoveResizeFinished.emit();
    }
    assert.deepEqual(frames.map(f => f.gesture_id), [1,1,2,2]);
    assert.ok(frames.every(f => !('alt_move_start' in f)));
    assert.deepEqual(frames.filter(f => f.type === 'UserDragEnded').map(f => f.move_only), [true, false]);
});

test('KWin retires only its own listeners and ignores queued calls after retirement', () => {
    const file = 'kwin-plasma6/contents/ui/main.qml';
    const frames = [];
    const root = {trackedWindows: {}, windowSignals: {}, lifetime: {live: true},
        hiddenSavedFlags: {}, queueEvent: f => frames.push(f)};
    const context = {root, monitorDebounceTimer: {restart() { frames.push('dock'); }}};
    loadKWinFunctions(context, ['disconnectWindow', 'pulsePending', 'recoveryFence',
        'pendingRepairs', 'retryFlagRepairs']);
    const other = () => {};
    const win = {internalId: 'a', caption: 'one'};
    const names = ['frameGeometryChanged', 'captionChanged', 'fullScreenChanged', 'minimizedChanged',
        'interactiveMoveResizeStarted', 'interactiveMoveResizeFinished'];
    for (const name of names) {
        win[name] = {
            listeners: new Set([other]),
            connect(fn) { this.listeners.add(fn); },
            disconnect(fn) {
                if (name === 'fullScreenChanged') throw Error('sender already gone');
                this.listeners.delete(fn);
            },
        };
    }
    root.trackWindow(win, false);
    root.trackWindow(win, false);
    const late = names.map(name => {
        assert.equal(win[name].listeners.size, 2);
        return [...win[name].listeners][1];
    });
    late[1]();
    assert.equal(frames[0].title, 'one');
    const remove = runInNewContext(`(${source(file, '        function onWindowRemoved(',
        '        function onWindowActivated(')})`, context);
    remove(win);
    assert.equal(frames.pop().type, 'WindowDestroyed');
    for (const name of names.filter(n => n !== 'fullScreenChanged')) {
        assert.deepEqual(win[name].listeners, new Set([other]));
    }
    const replacement = {...win, dock: true};
    root.trackWindow(replacement, false);
    remove(win); // Late retirement of the previous sender must not touch its successor.
    const dock = [...win.frameGeometryChanged.listeners][1];
    late.forEach(fn => fn());
    dock();
    assert.equal(frames.length, 2);
    assert.equal(frames[1], 'dock');
    context.workspaceSignals = {enabled: true};
    root.closeModalOverlay = () => {};
    root.restoreAllHiddenSync = () => {
        assert.equal(root.trackedWindows.a, replacement);
        dock(); // A synchronous notification during restore must be inert.
    };
    runInNewContext(source(file, '    Component.onDestruction:', '    // --- Helpers ---')
        .split('onDestruction:')[1], context);
    assert.deepEqual(win.frameGeometryChanged.listeners, new Set([other]));
    context.root = null;
    dock();
    late.forEach(fn => fn());
    assert.equal(frames.length, 2);
});
