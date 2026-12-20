import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {test} from 'node:test';
import {runInNewContext} from 'node:vm';

// Exercise the production QML JavaScript with the D-Bus call boundary captured.
const qml = readFileSync(new URL('../../../bridges/kwin-plasma6/contents/ui/main.qml', import.meta.url), 'utf8');
const push = qml.split('id: pushCall')[1].split('\n    }')[0];
const poll = qml.split('id: pollCall')[1].split('\n    }')[0];

function minimizeFixture() {
    const events = [];
    const later = [];
    const workspace = {desktops: [], activeWindow: null};
    const modalOverlay = {visible: false};
    const calls = [];
    const cleanup = {};
    for (const id of ['cleanupGetCompCall', 'cleanupNamesCall', 'cleanupUnregCall', 'cleanupFinishCall']) {
        cleanup[id] = {call() { calls.push(id); }};
    }
    const root = {
        trackedWindows: {}, windowSignals: {}, hiddenSavedFlags: {},
        lifetime: {live: true}, pendingEvents: events, snapshotFloor: 0, latestFocusGen: 0,
        focusFence: 0, wmActive: true,
    };
    for (const [, name, body] of qml.matchAll(/^    function (\w+)(\([^\n]*\) \{[\s\S]*?^    \})/gm)) {
        root[name] = runInNewContext(`(function ${body})`, {root, KWin: {Workspace: workspace},
            Qt: {callLater: fn => later.push(fn), rect: (x, y, width, height) => ({x, y, width, height})},
            roundRect: r => root.roundRect(r),
            ...cleanup, modalOverlay, modalFocusTimer: {stop() {}}, eventBatchTimer: {start() {}}});
    }
    function track(internalId) {
        let minimized = false;
        const win = {
            internalId, skipPager: true, skipSwitcher: false, skipTaskbar: false, frameGeometry: {},
            get minimized() { return minimized; },
            set minimized(value) {
                if (this.fail) throw Error('refused');
                if (this.refuse || minimized === value) return;
                minimized = value;
                if (!this.delay) this.minimizedChanged.emit?.();
                this.afterWrite?.(value);
            },
        };
        for (const signal of ['frameGeometryChanged', 'captionChanged', 'fullScreenChanged',
            'minimizedChanged', 'interactiveMoveResizeStarted', 'interactiveMoveResizeFinished']) {
            win[signal] = {connect(fn) { this.emit = fn; }, disconnect() { delete this.emit; }};
        }
        root.trackWindow(win, false);
        return win;
    }
    const hide = (...ids) => root.executeCommand({type: 'HideAndFocus',
        hides: ids.map(internal_id => ({internal_id, tx_gen: 1}))});
    const show = (...ids) => root.executeCommand({type: 'ShowAndMove',
        ops: ids.map(internal_id => ({internal_id, tx_gen: 2, is_native_fullscreen: true}))});
    const activations = () => events.filter(e => e.type === 'ExternalActivateWindowRequested')
        .map(e => e.internal_id);
    const focus = (internal_id, focus_gen, hides = []) =>
        root.executeCommand({type: 'HideAndFocus', hides, focus: {internal_id, focus_gen}});
    const receipts = () => events.filter(e => e.type === 'FocusApplied').map(e => [e.internal_id, e.focus_gen]);
    return {root, track, hide, show, events, activations, workspace, focus, later, receipts,
        modalOverlay, cleanup, calls};
}

test('KWin reports native restoration only after visibility and saved flags read back', () => {
    for (const fault of ['none', 'refuse', 'flags', 'user']) {
        const {track, hide, show, events} = minimizeFixture();
        const win = track('a');
        if (fault === 'user') win.minimized = true;
        else hide('a');
        if (fault === 'refuse') win.refuse = true;
        if (fault === 'flags') {
            Object.defineProperty(win, 'skipSwitcher', {get: () => true, set() {}});
        }
        show('a');
        const confirmed = () => events.some(e => e.type === 'FrameApplied' &&
            e.internal_id === 'a' && e.tx_gen === 2 && e.restored_hide === 1);
        assert.equal(confirmed(), fault === 'none', fault);
        if (fault === 'flags') {
            show('a');
            assert.equal(confirmed(), false, 'a retry must not forget refused flags');
        }
    }
});

test('KWin remembers only the latest applied hide on the same registration', () => {
    const {root, track, hide, events} = minimizeFixture();
    const a = track('a');
    hide('a');
    root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 3}]});
    const offer = tx_gen => root.executeCommand({type: 'ShowAndMove',
        ops: [{internal_id: 'a', tx_gen, is_native_fullscreen: true, unhide: true}]});
    offer(4);
    offer(5);
    assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, true]);
    root.disconnectWindow('a');
    delete root.trackedWindows.a;
    track('a');
    offer(6);
    assert.deepEqual(events.filter(e => e.restored_hide).map(e => [e.tx_gen, e.restored_hide]),
        [[4, 3], [5, 3]]);
});

test('Plasma Quit cannot finish a stale restore after deactivation starts a new epoch', () => {
    const {root, track, hide, events} = minimizeFixture();
    const win = track('a');
    hide('a');
    root.daemonEpoch = 1;
    Object.defineProperty(root, 'wmActive', {set(active) {
        assert.equal(active, false);
        root.daemonEpoch++;
    }});
    root.executeCommand({type: 'RestoreAll', token: 42});
    assert.equal(win.minimized, true);
    assert.equal(events.some(e => e.type === 'RestoreSummary'), false);
});

test('closing an old overlay preserves the replacement modal and cannot steal focus', () => {
    for (const deferred of [false, true]) {
        const {root, modalOverlay, workspace, later} = minimizeFixture();
        root.connected = false;
        root.pendingModalToken = 0;
        root.preModalWindow = {};
        const replacement = {};
        function reconnect() {
            root.connected = true;
            root.preModalWindow = replacement;
            root.modalBindings = ['new'];
        }
        if (!deferred) Object.defineProperty(modalOverlay, 'visible', {set: reconnect});
        root.closeModalOverlay();
        if (deferred) reconnect();
        for (const fn of later) fn();
        assert.equal(root.preModalWindow, replacement);
        assert.deepEqual(root.modalBindings, ['new']);
        assert.equal(workspace.activeWindow, null);
    }
});

test('KWin disconnect cleanup stops issuing calls on a stale reply at every stage', () => {
    for (const reset of ['connected', 'epoch', 'floor', 'destroy', 'none']) {
        for (const stage of [0, 1, 2, 3]) {
            const {root, cleanup, calls} = minimizeFixture();
            root.connected = false;
            root.daemonEpoch = 1;
            root.startKGlobalAccelCleanup();
            const chain = ['cleanupGetCompCall', 'cleanupNamesCall', 'cleanupUnregCall',
                'cleanupUnregCall', 'cleanupFinishCall'];
            for (const [i, id] of chain.entries()) {
                assert.equal(calls[i], id);
                if (stage === i) {
                    if (reset === 'connected') root.connected = true;
                    if (reset === 'epoch') root.daemonEpoch++;
                    if (reset === 'floor') root.snapshotFloor++;
                    if (reset === 'destroy') root.lifetime.live = false;
                }
                const signal = i === 2 ? 'onFailed' : 'onFinished';
                const body = qml.split(`id: ${id}`)[1].split('\n    }')[0]
                    .split(`${signal}: `)[1].split(/\n        on/)[0];
                runInNewContext(`(${body})`, {root, ...cleanup})(i === 0 ? ['/component'] : [['a', 'b']]);
                if (stage === i && reset !== 'none') {
                    assert.equal(calls.length, i + 1, `${reset} at ${id}`);
                    break;
                }
            }
            if (reset !== 'destroy') assert.equal(root.cleanupInFlight, false);
        }
    }
});

test('KWin disconnect watchdog cannot clean up shortcuts or spend retries after reconnect', () => {
    const source = qml.split('id: disconnectRestoreTimer')[1].match(/onTriggered: (\{[\s\S]*?\n        \})/)[1];
    for (const reset of ['overlay', 'connected', 'floor', 'epoch', 'none']) {
        const {root, track, hide, modalOverlay} = minimizeFixture();
        const a = track('a');
        const b = track('b');
        hide('a', 'b');
        root.connected = false;
        root.daemonEpoch = 1;
        root.recoveryAttempts = 1;
        let cleanups = 0;
        root.startKGlobalAccelCleanup = () => cleanups++;
        if (reset === 'overlay') Object.defineProperty(modalOverlay, 'visible', {
            set() { root.connected = true; },
        });
        a.afterWrite = () => {
            if (reset === 'connected') {
                root.connected = true;
                root.recoveryAttempts = 0;
            } else if (reset === 'epoch') root.daemonEpoch++;
            else if (reset === 'floor') root.snapshotFloor++;
        };
        runInNewContext(`(() => ${source})()`, {root});
        assert.equal(a.minimized, reset === 'overlay', reset);
        assert.equal(b.minimized, reset !== 'none', reset);
        if (reset === 'connected') {
            assert.ok(root.hiddenSavedFlags.a);
            assert.equal(a.skipTaskbar, true);
        }
        assert.equal(cleanups, reset === 'none' ? 1 : 0, reset);
        assert.equal(root.recoveryAttempts, reset === 'connected' ? 0 : reset === 'none' ? 2 : 1, reset);
    }
});

test('KWin stale recovery cannot release or certify a sibling re-hidden at the same generation', () => {
    for (const reset of ['floor', 'epoch', 'both']) {
        const {root, track, hide, events} = minimizeFixture();
        const a = track('a'), b = track('b');
        root.daemonEpoch = 1;
        hide('a', 'b');
        a.afterWrite = () => {
            if (reset !== 'epoch') root.snapshotFloor++;
            if (reset !== 'floor') root.daemonEpoch++;
            for (const registration of Object.values(root.windowSignals)) registration.txGen = 0;
            hide('b');
        };
        root.executeCommand({type: 'RestoreAll', token: 42});
        assert.equal(b.minimized, true, reset);
        assert.equal(root.hiddenSavedFlags.b.hideGen, 1);
        assert.equal(root.hiddenSavedFlags.b.epoch, root.daemonEpoch);
        assert.equal(events.some(e => e.type === 'RestoreSummary'), false, reset);
        root.executeCommand({type: 'RestoreAll', token: 43});
        assert.equal(b.minimized, false);
        assert.equal(events.at(-1).token, 43);
        assert.equal(events.at(-1).releases.b, 1);
    }
});

test('KWin shutdown repair cannot release a newer sibling hide', () => {
    const {root, track, hide, show, events} = minimizeFixture();
    const a = track('a'), b = track('b');
    hide('a');
    let blocked = true, skip = true;
    Object.defineProperty(a, 'skipSwitcher', {
        get() { return skip; },
        set(value) {
            if (blocked) throw Error('refused');
            skip = value;
            root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'b', tx_gen: 3}]});
        },
    });
    show('a');
    blocked = false;
    root.executeCommand({type: 'RestoreAll', token: 42});
    assert.equal(b.minimized, true);
    assert.equal(events.at(-1).failed, 1);
    assert.deepEqual({...events.at(-1).releases}, {a: 1});
});

test('KWin new epoch during minimize cannot certify the old hide', () => {
    const {root, track, hide, show, events} = minimizeFixture();
    const a = track('a');
    root.daemonEpoch = 1;
    a.afterWrite = minimized => {
        if (!minimized) return;
        root.snapshotFloor++;
        root.daemonEpoch++;
    };
    hide('a');
    show('a');
    assert.equal(events.some(e => e.type === 'WindowHidden' || e.restored_hide), false);
});

test('KWin epoch replacement during a setter fences sibling commands and deferred focus', () => {
    const {root, track, workspace, later} = minimizeFixture();
    const a = track('a'), b = track('b');
    track('c');
    a.afterWrite = () => root.handlePollEnvelope({daemon_epoch: 2, commands: []});
    root.handlePollEnvelope({daemon_epoch: 1, commands: [
        {type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 1}],
            focus: {internal_id: 'c', focus_gen: 1}},
        {type: 'HideAndFocus', hides: [{internal_id: 'b', tx_gen: 1}]},
    ]});
    later.forEach(fn => fn());
    assert.equal(root.daemonEpoch, 2);
    assert.equal(b.minimized, false);
    assert.equal(workspace.activeWindow, null);
    assert.equal(root.pendingEvents.some(e => e.type === 'WindowHidden' || e.type === 'FocusApplied'), false);
});

test('KWin repair retries skip flags without consuming user minimization', () => {
    const {root, track, hide, show, events} = minimizeFixture();
    const a = track('a');
    hide('a');
    let blocked = true, skip = true;
    Object.defineProperty(a, 'skipSwitcher', {
        get() { return skip; },
        set(value) { if (blocked) throw Error('refused'); skip = value; },
    });
    show('a');
    assert.equal(a.minimized, false);
    a.minimized = true;
    blocked = false;
    root.restoreAllHiddenSync();
    assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager],
        [true, false, false, true]);
    assert.equal(events.some(e => e.restored_hide), false);
});

test('KWin rejected activation, refused restore and nested minimize never confirm focus', () => {
    for (const fault of ['reject', 'refuse', 'nested']) {
        const {track, hide, show, workspace, focus, later, receipts} = minimizeFixture();
        const a = track('a'), b = track('b');
        workspace.activeWindow = b;
        if (fault === 'reject') {
            Object.defineProperty(workspace, 'activeWindow', {get: () => b, set() {}});
        } else {
            hide('a');
            if (fault === 'refuse') a.refuse = true;
            else a.afterWrite = value => { if (!value) a.minimized = true; };
            show('a');
        }
        focus('a', 1);
        later.shift()();
        assert.equal(workspace.activeWindow, b);
        assert.deepEqual(receipts(), [], fault);
    }
});

test('KWin confirms only the newest native focus and an actual desktop null', () => {
    const {track, workspace, focus, later, receipts} = minimizeFixture();
    track('a');
    const b = track('b');
    focus('a', 1);
    focus('b', 2);
    later.reverse().forEach(fn => fn());
    assert.equal(workspace.activeWindow, b);
    assert.deepEqual(receipts(), [['b', 2]]);
    later.length = 0;
    focus(null, 3);
    later.shift()();
    assert.equal(workspace.activeWindow, b);
    workspace.activeWindow = null;
    focus(null, 4);
    later.shift()();
    assert.deepEqual(receipts(), [['b', 2], [null, 4]]);
});

test('KWin restore, disable and full refresh cancel pending focus without consuming a new request', () => {
    for (const type of ['RestoreAll', 'UpdateRuntimeConfig', 'RequestFullRefresh', 'disconnect']) {
        const {root, track, workspace, focus, later, receipts} = minimizeFixture();
        const a = track('a');
        root.snapshotMonitors = () => [];
        focus('a', 1);
        if (type === 'disconnect') root.restoreAllHiddenSync();
        else root.executeCommand({type, wm_active: false});
        root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
        later.shift()();
        assert.equal(workspace.activeWindow, null, type);
        assert.deepEqual(receipts(), [], type);
        focus('a', 2);
        later.shift()();
        assert.equal(workspace.activeWindow, a);
        assert.deepEqual(receipts(), [['a', 2]]);
    }
});

test('KWin target identity and snapshot survive neither replacement nor reentrant activation', () => {
    for (const when of ['hide', 'deferred', 'setter', 'snapshot', 'minimize']) {
        const {root, track, workspace, focus, later, receipts} = minimizeFixture();
        const a = track('a'), b = track('b');
        const replace = () => {
            root.disconnectWindow('a');
            delete root.trackedWindows.a;
            track('a');
        };
        if (when === 'hide') b.afterWrite = replace;
        let active = null;
        Object.defineProperty(workspace, 'activeWindow', {get: () => active, set(win) {
            active = win;
            if (when === 'setter') replace();
            if (when === 'snapshot') root.snapshotFloor++;
            if (when === 'minimize') a.minimized = true;
        }});
        focus('a', 1, [{internal_id: 'b', tx_gen: 1}]);
        if (when === 'deferred') replace();
        later.forEach(fn => fn());
        if (when === 'hide' || when === 'deferred') assert.equal(active, null, when);
        assert.deepEqual(receipts(), [], when);
    }
});

test('KWin owned restore ignores duplicate signals without swallowing nested external activation', () => {
    const {track, hide, show, events, activations} = minimizeFixture();
    const a = track('a'), b = track('b');
    hide('a', 'b');
    a.afterWrite = () => {
        a.minimizedChanged.emit();
        b.minimized = false;
    };
    show('a', 'b');
    assert.deepEqual(activations(), ['b']);
    assert.equal(events.filter(e => e.type === 'FrameApplied').length, 2);
    assert.equal(events.some(e => e.type === 'WindowStateChanged'), false);
    for (const w of [a, b]) assert.deepEqual([w.skipTaskbar, w.skipSwitcher, w.skipPager], [false, false, true]);
});

test('KWin delayed hide notification cannot consume a later external unminimize', () => {
    const {root, track, hide, show, events, activations} = minimizeFixture();
    const a = track('a');
    a.delay = true;
    hide('a');
    show('a');
    root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 3}]});
    assert.equal(a.minimized, true);
    a.delay = false;
    a.minimized = false;
    a.minimizedChanged.emit();
    assert.deepEqual(activations(), ['a']);
    assert.equal(events.some(e => e.type === 'WindowStateChanged'), false);
    assert.equal(a.skipTaskbar, false);
});

test('KWin refused restore preserves ownership, retired listeners are unnecessary for recovery', () => {
    const {root, track, hide, show, activations} = minimizeFixture();
    const a = track('a');
    hide('a');
    a.refuse = true;
    show('a');
    assert.equal(a.minimized, true);
    a.refuse = false;
    a.fail = true;
    show('a');
    a.fail = false;
    a.minimized = false;
    assert.deepEqual(activations(), ['a']);
    hide('a');
    root.disconnectWindow('a');
    assert.equal(root.restoreAllHiddenSync(), 1);
    assert.equal(a.minimized, false);
    assert.equal(a.skipTaskbar, false);
});

test('KWin nested user minimize during show or recovery survives subsequent restores', () => {
    for (const [recovery, delay] of [[false, false], [true, false], [false, true], [true, true]]) {
        const {root, track, hide, show, events} = minimizeFixture();
        const a = track('a');
        hide('a');
        a.afterWrite = value => {
            if (!value) {
                a.delay = delay;
                a.minimized = true;
            }
        };
        if (recovery) root.restoreAllHiddenSync();
        else show('a');
        a.afterWrite = null;
        if (delay) a.minimizedChanged.emit();
        show('a');
        root.restoreAllHiddenSync();
        assert.equal(a.minimized, true);
        assert.equal(a.skipTaskbar, false);
        assert.deepEqual(events.filter(e => e.type === 'WindowStateChanged').map(e => e.is_minimized), [true]);
    }
});

test('KWin failed recovery restores manual access and keeps unresolved evidence through retry', () => {
    for (const fault of ['refuse', 'fail']) {
        const {root, track, hide, events, activations, workspace} = minimizeFixture();
        workspace.desktops = ['first', 'second'];
        const a = track('a'), b = track('b');
        hide('a', 'b');
        a[fault] = true;
        const saved = root.hiddenSavedFlags.a;
        for (const token of [41, 42]) {
            root.executeCommand({type: 'RestoreAll', token});
            assert.equal(root.wmActive, false, 'Quit must release desktop pinning');
            const next = {desktops: ['second']};
            root.pinWindowToDesktop0(next);
            assert.deepEqual(next.desktops, ['second']);
            assert.deepEqual(structuredClone(events.at(-1)), {
                type: 'RestoreSummary', token, restored: token === 41 ? 1 : 0, failed: 1,
                releases: {b: 1},
            });
            assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, true]);
            assert.equal(a.minimized, true);
            assert.equal(b.minimized, false);
            assert.equal(root.hiddenSavedFlags.a, saved);
        }
        a[fault] = false;
        if (fault === 'refuse') a.minimized = false;
        root.executeCommand({type: 'RestoreAll', token: 43});
        assert.deepEqual(structuredClone(events.at(-1)), {
            type: 'RestoreSummary', token: 43, restored: fault === 'refuse' ? 0 : 1, failed: 0,
            releases: {a: 1, b: 1},
        });
        assert.deepEqual(activations(), fault === 'refuse' ? ['a'] : []);
        assert.equal(a.minimized, false);
        assert.equal(root.hiddenSavedFlags.a, undefined);
    }
});

test('KWin recovery cannot restore a successor installed while processing an earlier window', () => {
    const {root, track, hide, events} = minimizeFixture();
    const a = track('a');
    track('b');
    hide('a', 'b');
    let successor;
    a.afterWrite = () => {
        root.disconnectWindow('b');
        delete root.trackedWindows.b;
        delete root.hiddenSavedFlags.b;
        successor = track('b');
        hide('b');
    };
    root.executeCommand({type: 'RestoreAll', token: 44});
    assert.deepEqual(structuredClone(events.at(-1)), {type: 'RestoreSummary', token: 44, restored: 1, failed: 1, releases: {a: 1}});
    assert.equal(successor.minimized, true);
    assert.equal(successor.skipTaskbar, true);
    assert.equal(root.hiddenSavedFlags.b.skipTaskbar, false);
});

test('KWin failed recovery cannot overwrite a newer hide during manual flag restoration', () => {
    const {root, track, hide, events} = minimizeFixture();
    const a = track('a');
    a.skipPager = false;
    hide('a');
    a.refuse = true;
    let taskbar = true, once = true;
    Object.defineProperty(a, 'skipTaskbar', {
        get() { return taskbar; },
        set(value) {
            taskbar = value;
            if (!once) return;
            once = false;
            root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 3}]});
        },
    });
    root.executeCommand({type: 'RestoreAll', token: 45});
    assert.deepEqual(structuredClone(events.at(-1)), {type: 'RestoreSummary', token: 45, restored: 0, failed: 1, releases: {}});
    assert.equal(root.windowSignals.a.txGen, 3);
    assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [true, true, true]);
    a.refuse = false;
    assert.equal(root.restoreAllHiddenSync(), 1);
    assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false]);
});

test('KWin newer show during successful recovery keeps its generation and finishes flag release', () => {
    const {root, track, hide, events} = minimizeFixture();
    const a = track('a');
    a.skipPager = false;
    hide('a');
    let taskbar = true, next = 2;
    Object.defineProperty(a, 'skipTaskbar', {
        get() { return taskbar; },
        set(value) {
            taskbar = value;
            if (!value) root.executeCommand({type: 'ShowAndMove', ops: [
                {internal_id: 'a', tx_gen: next, is_native_fullscreen: true},
            ]});
        },
    });
    root.executeCommand({type: 'RestoreAll', token: 46});
    assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false, false]);
    assert.equal(root.windowSignals.a.txGen, 2);
    assert.deepEqual(structuredClone(events.at(-1)), {type: 'RestoreSummary', token: 46, restored: 1, failed: 0, releases: {a: 1}});
    next = 5;
    root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 3}]});
    events.length = 0;
    root.executeCommand({type: 'ShowAndMove', ops: [{internal_id: 'a', tx_gen: 4, is_native_fullscreen: true}]});
    assert.deepEqual(events.filter(e => e.type === 'FrameApplied').map(e => e.tx_gen), [5]);
    assert.equal(root.windowSignals.a.txGen, 5);
});

test('KWin teardown returns user access even when unminimize fails', () => {
    for (const failure of ['refuse', 'fail']) {
        const {root, track, hide} = minimizeFixture();
        const a = track('a');
        hide('a');
        root.lifetime.live = false;
        root.disconnectWindow('a');
        a[failure] = true;
        assert.equal(root.restoreAllHiddenSync(), 0);
        assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, true]);
    }
});

test('KWin hide receipt requires uninterrupted ownership through synchronous minimize', () => {
    const {root, track, hide, events, activations} = minimizeFixture();
    const a = track('a'), b = track('b');
    a.afterWrite = () => {
        a.afterWrite = null;
        a.minimized = false;
        a.minimized = true;
    };
    hide('a', 'b');
    assert.deepEqual(activations(), ['a']);
    assert.deepEqual(events.filter(e => e.type === 'WindowStateChanged').map(e => e.is_minimized), [true]);
    assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, true]);
    assert.equal(root.restoreAllHiddenSync(), 1);
    assert.equal(a.minimized, true);
    assert.equal(b.minimized, false);
    assert.deepEqual(events.filter(e => e.type === 'WindowHidden').map(e => e.internal_id), ['b']);
});

test('KWin replacement hide cannot acknowledge the retired setter or lose its flags', () => {
    const {root, track, hide, events} = minimizeFixture();
    const old = track('a');
    let replacement;
    old.afterWrite = () => {
        root.disconnectWindow('a');
        delete root.trackedWindows.a;
        delete root.hiddenSavedFlags.a;
        replacement = track('a');
        root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 2}]});
    };
    hide('a');
    assert.deepEqual(events.filter(e => e.type === 'WindowHidden').map(e => e.tx_gen), [2]);
    assert.equal(root.restoreAllHiddenSync(), 1);
    assert.equal(replacement.minimized, false);
    assert.equal(replacement.skipTaskbar, false);
});

test('KWin stale restore cannot consume replacement ownership or acknowledge its frame', () => {
    for (const phase of ['restore', 'release', 'recovery']) {
        const {root, track, hide, show, events} = minimizeFixture();
        const old = track('a');
        hide('a');
        let replacement;
        const replace = () => {
            root.disconnectWindow('a');
            delete root.trackedWindows.a;
            delete root.hiddenSavedFlags.a;
            replacement = track('a');
            replacement.skipPager = false;
            root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 3}]});
        };
        if (phase === 'release') {
            Object.defineProperty(old, 'skipTaskbar', {set: replace});
        } else {
            old.afterWrite = replace;
        }
        if (phase === 'recovery') assert.equal(root.restoreAllHiddenSync(), 0);
        else show('a');
        assert.equal(root.windowSignals.a.txGen, 3);
        assert.equal(events.some(e => e.type === 'FrameApplied'), false);
        assert.equal(root.hiddenSavedFlags.a.skipPager, false);
        assert.equal(replacement.minimized, true);
        assert.equal(root.restoreAllHiddenSync(), 1);
        assert.equal(replacement.minimized, false);
        assert.deepEqual([replacement.skipTaskbar, replacement.skipSwitcher, replacement.skipPager],
            [false, false, false]);
    }
});

test('KWin nested same-window hide keeps the original user flags during release', () => {
    const {root, track, hide, show, events} = minimizeFixture();
    const a = track('a');
    a.skipPager = false;
    hide('a');
    let taskbar = true, once = true;
    Object.defineProperty(a, 'skipTaskbar', {
        get() { return taskbar; },
        set(value) {
            taskbar = value;
            if (!once) return;
            once = false;
            root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 3}]});
        },
    });
    show('a');
    assert.equal(events.some(e => e.type === 'FrameApplied'), false);
    assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [true, true, true, true]);
    assert.equal(root.restoreAllHiddenSync(), 1);
    assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false, false]);
});

test('KWin deferred native minimize during skip writes wins ownership before bridge minimize', () => {
    for (const flag of ['skipTaskbar', 'skipSwitcher', 'skipPager']) {
        const {root, track, hide, events, activations} = minimizeFixture();
        const a = track('a'), b = track('b');
        a.skipPager = false;
        a.delay = true;
        let state = false;
        Object.defineProperty(a, flag, {
            get() { return state; },
            set(value) {
                state = value;
                if (value) a.minimized = true;
            },
        });
        hide('a', 'b');
        a.minimizedChanged.emit();
        assert.deepEqual(events.filter(e => e.type === 'WindowHidden').map(e => e.internal_id), ['b']);
        assert.deepEqual(events.filter(e => e.type === 'WindowStateChanged').map(e => e.is_minimized), [true]);
        assert.deepEqual(activations(), []);
        assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false]);
        assert.equal(root.restoreAllHiddenSync(), 1);
        assert.equal(a.minimized, true);
        assert.equal(b.minimized, false);
    }
});

test('KWin repeated hide cannot erase an outstanding external activation', () => {
    const {track, hide, activations} = minimizeFixture();
    const a = track('a');
    hide('a');
    a.delay = true;
    a.minimized = false;
    hide('a');
    a.minimizedChanged.emit();
    assert.deepEqual(activations(), ['a']);
    assert.equal(a.minimized, false);
});

test('KWin external unminimize preceding show wins even with its notification deferred', () => {
    const {root, track, hide, show, events, activations} = minimizeFixture();
    const a = track('a');
    hide('a');
    a.delay = true;
    a.minimized = false;
    show('a');
    a.delay = false;
    a.minimized = true;
    a.minimizedChanged.emit();
    root.restoreAllHiddenSync();
    assert.deepEqual(activations(), ['a']);
    assert.deepEqual(events.filter(e => e.type === 'WindowStateChanged').map(e => e.is_minimized), [true]);
    assert.equal(a.minimized, true);
    assert.equal(a.skipTaskbar, false);
});

function fixture() {
    const sent = [];
    const root = {
        connected: true, bridgeId: 'one', daemonEpoch: 7, batchSerial: 0,
        pushFailCount: 0, inFlightBatch: '', pendingEvents: [{type: 'FullSnapshot'}],
        trackedWindows: {}, windowSignals: {}, latestFocusGen: 0, lifetime: {live: true}, snapshotMonitors: () => [],
    };
    const pushCall = {call() { sent.push(this.arguments[0]); }};
    const pollCall = {call() {}};
    const eventBatchTimer = {start() { this.running = true; }};
    const context = {root, pushCall, pollCall, eventBatchTimer, Qt: {callLater: fn => fn()},
        reconnectTimer: {start() { this.running = true; }},
        disconnectRestoreTimer: {start() { this.running = true; }, stop() { this.running = false; }},
        modalFocusTimer: {stop() {}}, modalOverlay: {visible: true}};
    for (const name of ['flushEvents', 'startPoll', 'closeModalOverlay', 'recoveryFence', 'handlePollEnvelope', 'executeCommand', 'verifiedRelease', 'queueEvent', 'affectsGrab', 'pollFailed']) {
        const source = qml.match(new RegExp(`function ${name}\\([^)]*\\) \\{[\\s\\S]*?\\n    \\}`))[0];
        root[name] = runInNewContext(`(${source})`, context);
    }
    for (const name of ['onFailed', 'onFinished']) {
        const source = push.match(new RegExp(`${name}: ([\\s\\S]*?\\n        \\})`))[1];
        root[name] = runInNewContext(`(${source})`, context);
    }
    root.pollFinished = runInNewContext(`(${poll.match(/onFinished: ([\s\S]*?\n        \})/)[1]})`, context);
    return {root, sent, pollCall, eventBatchTimer, context};
}

for (const setter of ['setMaximize', 'desktops', 'tile', 'frameGeometry']) {
    test(`KWin hide during ${setter} supersedes the in-progress move`, () => {
        const {root, track, workspace, events} = minimizeFixture();
        const a = track('a');
        workspace.desktops = [{}];
        const original = a.frameGeometry;
        const target = {x: 10, y: 20, width: 400, height: 300};
        const interrupt = () => root.executeCommand({type: 'HideAndFocus',
            hides: [{internal_id: 'a', tx_gen: 3}]});
        let frame = original;
        a.moveable = a.resizeable = true;
        a.setMaximize = setter === 'setMaximize' ? interrupt : () => assert.equal(a.minimized, false);
        if (setter === 'desktops' || setter === 'tile') {
            Object.defineProperty(a, setter, {set: interrupt});
        }
        Object.defineProperty(a, 'frameGeometry', {
            get: () => frame,
            set(value) {
                frame = value;
                if (setter === 'frameGeometry') interrupt();
            },
        });
        root.executeCommand({type: 'ShowAndMove', ops: [{internal_id: 'a', tx_gen: 2, target_rect: target}]});
        assert.equal(root.windowSignals.a.txGen, 3);
        assert.deepEqual(frame, setter === 'frameGeometry' ? target : original);
        assert.equal(events.some(e => e.type === 'FrameApplied'), false);
        assert.equal(a.minimized, true);
        assert.equal(root.restoreAllHiddenSync(), 1);
        assert.equal(a.minimized, false);
    });
}

test('KWin reentrant sibling restore reports the original hide only for the winning show', () => {
    const {root, track, hide, events} = minimizeFixture();
    const a = track('a');
    const b = track('b');
    hide('b');
    const restore = tx_gen => ({internal_id: 'b', tx_gen, unhide: true, is_native_fullscreen: true});
    a.moveable = a.resizeable = true;
    a.setMaximize = () => root.executeCommand({type: 'ShowAndMove', ops: [restore(3)]});
    root.executeCommand({type: 'ShowAndMove', ops: [
        {internal_id: 'a', tx_gen: 2, target_rect: {x: 10, y: 20, width: 400, height: 300}},
        restore(2),
    ]});
    assert.equal(root.windowSignals.b.txGen, 3);
    assert.deepEqual([b.minimized, b.skipTaskbar, b.skipSwitcher, b.skipPager], [false, false, false, true]);
    assert.deepEqual(events.filter(e => e.type === 'FrameApplied' && e.internal_id === 'b')
        .map(e => [e.tx_gen, e.restored_hide]), [[3, 1]]);
});

test('KWin unmaximize cannot let a stale sibling move undo a newer hide', () => {
    const {root, track, events} = minimizeFixture();
    const a = track('a'), b = track('b');
    a.moveable = a.resizeable = true;
    a.setMaximize = () => root.executeCommand({type: 'HideAndFocus',
        hides: [{internal_id: 'b', tx_gen: 3}]});
    root.executeCommand({type: 'ShowAndMove', ops: [
        {internal_id: 'a', tx_gen: 2, target_rect: {x: 10, y: 20, width: 400, height: 300}},
        {internal_id: 'b', tx_gen: 2, is_native_fullscreen: true},
    ]});
    assert.equal(b.minimized, true);
    assert.equal(root.windowSignals.b.txGen, 3);
    assert.deepEqual(events.filter(e => e.type === 'FrameApplied').map(e => e.internal_id), ['a']);
});

test('KWin later poll command cannot undo a newer hide from an earlier setter', () => {
    const {root, track, events} = minimizeFixture();
    const a = track('a'), b = track('b');
    a.moveable = a.resizeable = true;
    a.setMaximize = () => root.executeCommand({type: 'HideAndFocus',
        hides: [{internal_id: 'b', tx_gen: 3}]});
    root.handlePollEnvelope({commands: [
        {type: 'ShowAndMove', ops: [{internal_id: 'a', tx_gen: 2, target_rect: {}}]},
        {type: 'ShowAndMove', ops: [{internal_id: 'b', tx_gen: 2, is_native_fullscreen: true}]},
    ]});
    assert.equal(b.minimized, true);
    assert.equal(root.windowSignals.b.txGen, 3);
    assert.deepEqual(events.filter(e => e.type === 'FrameApplied').map(e => e.internal_id), ['a']);
});

test('KWin handshake during a move fences later commands in the same poll', () => {
    const {root, track, events} = minimizeFixture();
    const a = track('a');
    track('b');
    a.moveable = a.resizeable = true;
    a.setMaximize = () => root.snapshotFloor++;
    root.handlePollEnvelope({commands: [
        {type: 'ShowAndMove', ops: [{internal_id: 'a', tx_gen: 2, target_rect: {}}]},
        {type: 'ShowAndMove', ops: [{internal_id: 'b', tx_gen: 2, is_native_fullscreen: true}]},
    ]});
    assert.equal(root.windowSignals.b.txGen, 0);
    assert.equal(events.some(e => e.type === 'FrameApplied'), false);
});

test('KWin stale show observes a delayed user minimize without pinning the window', () => {
    const {track, workspace, show, events} = minimizeFixture();
    const a = track('a');
    workspace.desktops = ['first', 'second'];
    a.desktops = ['second'];
    a.delay = true;
    a.minimized = true;
    show('a');
    assert.deepEqual(a.desktops, ['second']);
    assert.deepEqual(events.filter(e => e.type === 'WindowStateChanged').map(e => e.is_minimized), [true]);
    a.minimized = false;
    a.minimizedChanged.emit();
    assert.deepEqual(events.filter(e => e.type === 'WindowStateChanged').map(e => e.is_minimized), [true, false]);
});

test('KWin unmaximize cannot move a retired, superseded or user-minimized window', () => {
    for (const fault of ['replacement', 'teardown', 'handshake', 'minimize', 'newerShow']) {
        const {root, track, show, events} = minimizeFixture();
        const a = track('a');
        const original = a.frameGeometry;
        a.moveable = a.resizeable = true;
        a.setMaximize = () => {
            if (fault === 'replacement') {
                root.disconnectWindow('a');
                delete root.trackedWindows.a;
                track('a');
            } else if (fault === 'teardown') root.lifetime.live = false;
            else if (fault === 'handshake') root.snapshotFloor++;
            else if (fault === 'minimize') a.minimized = true;
            else show('a');
        };
        root.executeCommand({type: 'ShowAndMove', ops: [{internal_id: 'a', tx_gen: 1,
            target_rect: {x: 10, y: 20, width: 400, height: 300}}]});
        assert.equal(a.frameGeometry, original, fault);
        assert.deepEqual(events.filter(e => e.type === 'FrameApplied').map(e => e.tx_gen),
            fault === 'newerShow' ? [2] : [], fault);
    }
});

test('buffered geometry retains its capture generation across two moves and resets at handshake', () => {
    const {root, context} = fixture();
    root.windowSignals = {};
    root.hiddenSavedFlags = {};
    root.pendingEvents = [];
    root.roundRect = r => r;
    root.pinWindowToDesktop0 = () => {};
    root.snapshotWindow = () => ({});
    context.Qt.rect = (x, y, width, height) => ({x, y, width, height});
    const win = {internalId: 'a', moveable: true, resizeable: true,
        setMaximize() { this.frameGeometryChanged.emit(); },
        get frameGeometry() { return this.frame; },
        set frameGeometry(r) { this.frame = r; this.frameGeometryChanged.emit(); }};
    for (const name of ['frameGeometryChanged', 'captionChanged', 'fullScreenChanged', 'minimizedChanged',
        'interactiveMoveResizeStarted', 'interactiveMoveResizeFinished']) {
        win[name] = {connect(fn) { this.emit = fn; }};
    }
    const track = qml.match(/function trackWindow\([^)]*\) \{[\s\S]*?\n    \}/)[0];
    runInNewContext(`(${track})`, context)(win, false);
    win.frameGeometry = {x: 0, y: 0, width: 800, height: 600};
    for (const tx_gen of [7, 8]) {
        root.executeCommand({type: 'ShowAndMove', ops: [{internal_id:'a', tx_gen, target_rect:win.frame}]});
    }
    const tags = () => Array.from(root.pendingEvents).filter(e => e.type === 'WindowGeometryObserved').map(e => e.tx_gen);
    assert.deepEqual(tags(), [0, 0, 7, 7, 8]);
    // In-band resync can replay only a sibling's commands. The unaffected
    // registration must retain its generation until a real handshake.
    const snapshot = qml.match(/function sendFullSnapshot\([^)]*\) \{[\s\S]*?\n    \}/)[0];
    runInNewContext(`(${snapshot})`, context)();
    win.frameGeometryChanged.emit();
    assert.equal(tags().at(-1), 8);
    // A native minimize wins ownership, but the hide superseded the move.
    win.minimized = true;
    root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 9}]});
    assert.equal(root.hiddenSavedFlags.a, undefined);
    win.frameGeometryChanged.emit();
    assert.deepEqual(tags().slice(-2), [8, 9]);
    root.connected = false;
    root.startPoll();
    win.frameGeometryChanged.emit();
    assert.deepEqual(tags(), [0]);
});

test('a superseded poll cannot replenish the recovery budget', () => {
    const {root} = fixture();
    root.startPoll();
    root.recoveryAttempts = 2;
    root.pollFinished([JSON.stringify({daemon_epoch: 7, seq: 2, commands: [],
        superseded: true, resync_required: false})]);
    assert.equal(root.recoveryAttempts, 2);
    assert.equal(root.connected, false);
});

test('only a valid poll reply releases events behind the snapshot floor', () => {
    const valid = {daemon_epoch: 7, seq: 2, commands: [], superseded: false, resync_required: false};
    for (const reply of [[], ['{'], ['null'], ['{}'], [JSON.stringify({...valid, seq: -1})],
        [JSON.stringify({...valid, commands: null})]]) {
        const {root, sent, context} = fixture();
        root.reconcilePending = true;
        root.startPoll();
        root.queueEvent({type: 'HotkeyTriggered', binding_id: 88});
        root.pollFinished(reply);
        root.flushEvents();
        assert.equal(sent.length, 0);
        assert.equal(root.connected, false);
        assert.equal(context.reconnectTimer.running, true);
        root.startPoll();
        root.queueEvent({type: 'UserDragStarted', gesture_id: 2});
        root.pollFinished([JSON.stringify(valid)]);
        assert.deepEqual(JSON.parse(sent[0]).events, [{type: 'UserDragStarted', gesture_id: 2}]);
    }
});

test('loss during snapshot capture relatches; a discarded push cannot trigger another repair', () => {
    const {root, sent, pollCall} = fixture();
    root.queueEvent({type: 'UserDragStarted', gesture_id: 1});
    root.flushEvents();
    for (let i = 0; i < 2; i++) {
        root.queueEvent({type: 'WindowDestroyed', internal_id: 'a'});
        for (let j = 0; j < 2048; j++) {
            root.queueEvent({type: 'WindowGeometryObserved'});
        }
        root.pollInFlight = false;
        root.connected = true;
        root.handlePollEnvelope({daemon_epoch: 7, seq: i + 1});
        root.startPoll();
        assert.equal(JSON.parse(pollCall.arguments[0]).batch_floor, i + 2);
    }
    root.connected = true;
    root.queueEvent({type: 'UserDragStarted', gesture_id: 2});
    root.flushEvents();
    assert.equal(sent.length, 1);
    root.onFinished([false]);
    assert.equal(sent.length, 2);
    assert.deepEqual(JSON.parse(sent[1]).events, [{type: 'UserDragStarted', gesture_id: 2}]);
    root.pollInFlight = false;
    root.startPoll();
    assert.equal(JSON.parse(pollCall.arguments[0]).batch_floor, undefined);
});

test('lost command feedback cannot generate repeated snapshot polls', () => {
    const {root, pollCall, sent} = fixture();
    root.pendingEvents = [];
    for (let i = 0; i < 3; i++) {
        root.queueEvent({type: 'FrameApplied'});
        for (let j = 0; j < 4; j++) {
            root.flushEvents();
            root.onFailed();
        }
        root.pollInFlight = false;
        root.startPoll();
        assert.equal(JSON.parse(pollCall.arguments[0]).batch_floor, undefined);
    }
    assert.equal(sent.length, 12);
});

for (const [loss, reply] of [
    ['overflow'], ['exhausted retries'], ['rejected batch', [false]],
    ['missing reply', undefined], ['empty reply', []], ['non-boolean reply', ['true']],
    ['extra reply argument', [true, false]],
]) {
    test(`${loss} fences a lost drag end before later actions`, () => {
        const {root, sent, pollCall} = fixture();
        root.pendingEvents = [];
        root.pollInFlight = true;
        root.queueEvent({type: 'UserDragStarted', gesture_id: 1});
        root.flushEvents();
        root.onFinished([true]);
        root.queueEvent({type: 'UserDragEnded', gesture_id: 1});
        if (loss === 'overflow') {
            for (let i = 0; i < 2048; i++) {
                root.queueEvent({type: 'HotkeyTriggered', binding_id: i});
            }
        } else if (loss === 'exhausted retries') {
            for (let i = 0; i < 4; i++) {
                root.flushEvents();
                root.onFailed();
            }
            assert.equal(sent.length, 5);
        } else {
            root.flushEvents();
            root.onFinished(reply);
        }
        const before = sent.length;
        root.queueEvent({type: 'HotkeyTriggered', binding_id: 99});
        root.flushEvents();
        assert.equal(sent.length, before, 'published actions before reconciling');
        root.pollInFlight = false;
        root.startPoll();
        const snapshot = JSON.parse(pollCall.arguments[0]);
        assert.ok(snapshot.batch_floor > JSON.parse(sent.at(-1)).batch_seq);
        assert.deepEqual(snapshot.windows, []);
        root.queueEvent({type: 'UserDragStarted', gesture_id: 2});
        root.flushEvents();
        assert.equal(sent.length, before);
        root.connected = true;
        root.handlePollEnvelope({daemon_epoch: 7, seq: 2});
        const fresh = JSON.parse(sent.at(-1));
        assert.deepEqual(fresh.events, [{type: 'UserDragStarted', gesture_id: 2}]);
        assert.ok(fresh.batch_seq > snapshot.batch_floor);
    });
}

test('an old modal close cannot restore focus across snapshot capture', () => {
    const {root, context} = fixture();
    let restore;
    context.KWin = {Workspace: {activeWindow: 'current'}};
    context.Qt.callLater = fn => { restore = fn; };
    root.snapshotFloor = 0;
    root.pendingModalToken = 0;
    root.preModalWindow = {};
    root.closeModalOverlay();
    root.connected = false;
    root.startPoll();
    restore();
    assert.equal(context.KWin.Workspace.activeWindow, 'current');
});

test('queued modal and layout focus are inert after script destruction', () => {
    const {root, context} = fixture();
    const queued = [];
    context.KWin = {Workspace: {activeWindow: 'current'}};
    context.Qt.callLater = fn => queued.push(fn);
    root.pendingModalToken = 0;
    root.preModalWindow = {};
    root.closeModalOverlay();
    root.trackedWindows.tile = {};
    root.pendingEvents = [];
    root.executeCommand({type: 'HideAndFocus', focus: {internal_id: 'tile', focus_gen: 8}});
    assert.equal(queued.length, 2);
    root.lifetime.live = false;
    context.root = null;
    queued.forEach(fn => fn());
    assert.equal(context.KWin.Workspace.activeWindow, 'current');
    assert.deepEqual(root.pendingEvents, []);
});

test('epoch replacement discards unsent native receipts but retains window events', () => {
    const {root, sent} = fixture();
    root.pendingEvents = [];
    for (const type of ['FrameApplied', 'WindowHidden', 'RestoreSummary', 'FocusApplied']) {
        root.queueEvent({type, token: 42, restored_hide: 1});
    }
    root.queueEvent({type: 'WindowDestroyed', internal_id: 'a'});
    root.handlePollEnvelope({daemon_epoch: 8, seq: 1});
    assert.deepEqual(JSON.parse(sent[0]).events, [{type: 'WindowDestroyed', internal_id: 'a'}]);
});

test('epoch replacement retires modal input before capture and preserves a new grab', () => {
    const {root, sent} = fixture();
    root.modalBindings = [{id: 37}];
    root.pendingModalToken = 8;
    root.connected = false;
    root.startPoll();
    assert.equal(root.modalBindings.length, 0);
    assert.equal(root.pendingModalToken, 0);
    root.pendingEvents.push({type: 'UserDragStarted', gesture_id: 3});
    root.connected = true;
    root.handlePollEnvelope({daemon_epoch: 8, seq: 1});
    assert.deepEqual(JSON.parse(sent[0]), {
        daemon_epoch: 8, bridge_id: 'one', batch_seq: 2,
        events: [{type: 'UserDragStarted', gesture_id: 3}],
    });
});

test('retry is byte-identical, never merges new events, and stops after three retries', () => {
    const {root, sent, eventBatchTimer} = fixture();
    root.flushEvents();
    root.onFailed();
    assert.equal(eventBatchTimer.running, true);
    root.flushEvents();
    root.pendingEvents.push({type: 'UserDragEnded'});
    for (let i = 0; i < 3; i++) {
        root.onFailed();
        root.flushEvents();
    }
    assert.deepEqual(sent.slice(0, 4), Array(4).fill(sent[0]));
    assert.equal(JSON.parse(sent[4]).batch_seq, 2);
    assert.deepEqual(JSON.parse(sent[4]).events, [{type: 'UserDragEnded'}]);
});

test('snapshot fences outstanding calls and preserves only later events', () => {
    const {root, sent, pollCall} = fixture();
    root.flushEvents();
    root.connected = false;
    root.pendingEvents.push({type: 'Old'});
    root.startPoll();
    assert.equal(JSON.parse(pollCall.arguments[0]).batch_floor, 2);
    root.connected = true;
    root.pendingEvents.push({type: 'New'});
    root.flushEvents();
    assert.equal(sent.length, 1);
    root.onFailed();
    root.flushEvents();
    assert.equal(JSON.parse(sent[1]).batch_seq, 3);
    assert.deepEqual(JSON.parse(sent[1]).events, [{type: 'New'}]);
    root.onFinished();
    assert.equal(root.inFlightBatch, '');
});
