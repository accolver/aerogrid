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

test('KWin pairs across windows without inferring modifiers', () => {
    const track = source('kwin-plasma6/contents/ui/main.qml', '    function trackWindow(', '    function pinWindowToDesktop0(');
    const frames = [];
    const root = { trackedWindows: {}, gestureSerial: 0, queueEvent: f => frames.push(f), roundRect: r => r };
    const trackWindow = runInNewContext(`(${track})`, { root });
    for (const internalId of ['a', 'b']) {
        const win = { internalId, frameGeometry: { x: 12 } };
        for (const name of ['frameGeometryChanged', 'captionChanged', 'fullScreenChanged', 'minimizedChanged', 'interactiveMoveResizeStarted', 'interactiveMoveResizeFinished']) {
            win[name] = { connect(fn) { this.emit = fn; } };
        }
        trackWindow(win, false);
        win.interactiveMoveResizeStarted.emit();
        win.interactiveMoveResizeFinished.emit();
        win.interactiveMoveResizeFinished.emit();
    }
    assert.deepEqual(frames.map(f => f.gesture_id), [1,1,2,2]);
    assert.ok(frames.every(f => !('alt_move_start' in f)));
});
