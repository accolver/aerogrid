import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {runInNewContext} from 'node:vm';

const source = readFileSync(new URL('../../../bridges/kwin-plasma6/contents/ui/main.qml', import.meta.url), 'utf8');

test('RestoreAll reports a refused unminimize and retains ownership for retry', () => {
    const replies = [];
    const root = {
        wmActive: true,
        trackedWindows: {a: {minimized: true}, b: {minimized: true}},
        hiddenSavedFlags: {a: {}, b: {}},
        pendingMinimizeOps: {},
        closeModalOverlay() {},
        queueEvent(event) { replies.push({...event}); },
    };
    const KWin = {Workspace: {desktops: ['first', 'second']}};
    for (const name of ['incPendingMinimize', 'unminimizeOwned', 'restoreAllHiddenSync', 'executeCommand', 'pinWindowToDesktop0']) {
        const start = source.indexOf(`    function ${name}(`);
        assert.notEqual(start, -1);
        const end = source.indexOf('\n    }', start);
        root[name] = runInNewContext(`(${source.slice(start, end + 6)})`, {root, KWin});
    }
    Object.defineProperty(root.trackedWindows.b, 'minimized', {writable: false});
    root.executeCommand({type: 'RestoreAll', token: 42});
    assert.equal(root.wmActive, false, 'Quit must release desktop pinning');
    const next = {desktops: ['second']};
    root.pinWindowToDesktop0(next);
    assert.deepEqual(next.desktops, ['second']);
    assert.deepEqual(replies, [{type: 'RestoreSummary', token: 42, restored: 1, failed: 1}]);
    assert.deepEqual(Object.keys(root.hiddenSavedFlags), ['b']);
    Object.defineProperty(root.trackedWindows.b, 'minimized', {writable: true});
    root.executeCommand({type: 'RestoreAll', token: 43});
    assert.deepEqual(replies[1], {type: 'RestoreSummary', token: 43, restored: 1, failed: 0});
    assert.deepEqual(Object.keys(root.hiddenSavedFlags), []);
});
