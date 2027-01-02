import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {test} from 'node:test';
import {runInNewContext} from 'node:vm';

// Exercise the production QML JavaScript with the D-Bus call boundary captured.
const qml = readFileSync(new URL('../../../bridges/kwin-plasma6/contents/ui/main.qml', import.meta.url), 'utf8');
const push = qml.split('id: pushCall')[1].split('\n    }')[0];
const poll = qml.split('id: pollCall')[1].split('\n    }')[0];
const disconnectRestore = qml.split('id: disconnectRestoreTimer')[1].match(/onTriggered: (\{[\s\S]*?\n        \})/)[1];

function minimizeFixture() {
    const events = [];
    const later = [];
    const workspace = {desktops: [], activeWindow: null};
    const modalOverlay = {visible: false};
    const root = {
        trackedWindows: {}, windowSignals: {}, hiddenSavedFlags: {},
        lifetime: {live: true}, pendingEvents: events, snapshotFloor: 0, latestFocusGen: 0,
        focusFence: 0, wmActive: true,
    };
    for (const [, name, body] of qml.matchAll(/^    function (\w+)(\([^\n]*\) \{[\s\S]*?^    \})/gm)) {
        root[name] = runInNewContext(`(function ${body})`, {root, KWin: {Workspace: workspace},
            Qt: {callLater: fn => later.push(fn), rect: (x, y, width, height) => ({x, y, width, height}),
                point: (x, y) => ({x, y})},
            roundRect: r => root.roundRect(r),
            modalOverlay, modalFocusTimer: {stop() {}}, eventBatchTimer: {start() {}}});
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
        modalOverlay};
}

test('KWin ActivateWindow falls back from a stale ID to a normal PID match in Workspace.windows', () => {
    const {root, workspace, track, later} = minimizeFixture();
    const stale = track('stale');
    stale.pid = 41;
    const target = {pid: 42, normalWindow: true, minimized: true};
    workspace.windows = [stale, {pid: 42, normalWindow: true, deleted: true},
        {pid: 42, normalWindow: true, dock: true}, {pid: 42, dialog: true}, target];
    Object.defineProperty(workspace, 'windowList', {
        get() { assert.fail('the declarative wrapper only exposes Workspace.windows'); },
    });
    root.executeCommand({type: 'ActivateWindow', internal_id: 'stale', pid: 42});
    assert.equal(workspace.activeWindow, target);
    assert.equal(target.minimized, false);
    workspace.activeWindow = null;
    later.shift()();
    assert.equal(workspace.activeWindow, target);
    workspace.activeWindow = null;
    root.executeCommand({type: 'ActivateWindow', pid: 43});
    assert.equal(workspace.activeWindow, null);
});

test('RestoreAll retries only the refused window and reports both release generations', () => {
    const {root, track, hide, events, workspace} = minimizeFixture();
    workspace.desktops = ['first', 'second'];
    const a = track('a');
    const b = track('b');
    hide('a', 'b');
    b.refuse = true;
    root.executeCommand({type: 'RestoreAll', token: 42});
    assert.equal(root.wmActive, false);
    const next = {desktops: ['second']};
    root.pinWindowToDesktop0(next);
    assert.deepEqual(next.desktops, ['second']);
    assert.deepEqual(structuredClone(events.at(-1)), {
        type: 'RestoreSummary', token: 42, restored: 1, failed: 1, releases: {a: 1},
    });
    assert.equal(a.minimized, false);
    assert.equal(b.minimized, true);
    assert.deepEqual(Object.keys(root.hiddenSavedFlags), ['b']);
    b.refuse = false;
    root.executeCommand({type: 'RestoreAll', token: 43});
    assert.deepEqual(structuredClone(events.at(-1)), {
        type: 'RestoreSummary', token: 43, restored: 1, failed: 0, releases: {a: 1, b: 1},
    });
    assert.equal(b.minimized, false);
    assert.deepEqual(Object.keys(root.hiddenSavedFlags), []);
});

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

const scope = `_k_session:${'a'.repeat(32)}`;
const orphanA = `${scope}:1.43:mode-main-id-1`;
const orphanB = `${scope}:1.43:mode-main-id-2`;
const replacement = `${scope}:1.44:mode-main-id-1`;
const cleanupReplies = [['/component/aerogrid'], [[orphanA, orphanB]], [false], [true], [true]];

function cleanupFixture() {
    const {root, context, pollCall} = fixture();
    context.Qt.callLater = () => {};
    root.connected = false;
    root.connectionToken = {};
    root.snapshotFloor = 0;
    root.recoveryAttempts = 0;
    const calls = [];
    let pending;
    for (const id of ['cleanupGetCompCall', 'cleanupNamesCall', 'cleanupUnregCall', 'cleanupOwnerCall']) {
        context[id] = {call() {
            assert.equal(pending, undefined, 'overlapping cleanup');
            pending = id;
            calls.push([id, ...this.arguments]);
        }};
    }
    for (const [, name, body] of qml.matchAll(/^    function (\w+)(\([^\n]*\) \{[\s\S]*?^    \})/gm)) {
        if (!root[name]) root[name] = runInNewContext(`(function ${body})`, context);
    }
    function reply(args, signal = 'onFinished') {
        const body = qml.split(`id: ${pending}`)[1].split('\n    }')[0]
            .split(`${signal}: `)[1].split(/\n        on/)[0];
        pending = undefined;
        runInNewContext(`(${body})`, context)(args);
    }
    const fail = runInNewContext(`(${poll.split('onFailed: ')[1].trim()})`, context);
    function failedPoll() {
        const floor = root.snapshotFloor;
        root.startPoll();
        assert.equal(JSON.parse(pollCall.arguments[0]).batch_floor, floor + 1);
        fail();
        assert.equal(root.connected, false);
    }
    function accept(superseded = false, epoch = root.daemonEpoch) {
        root.pollFinished([JSON.stringify({daemon_epoch: epoch, seq: 1, commands: [],
            superseded, resync_required: false})]);
    }
    const retry = context.cleanupRetryTimer;
    retry.fire = () => runInNewContext(qml.split('id: cleanupRetryTimer')[1].match(/onTriggered: (.*)/)[1], context);
    return {root, calls, reply, failedPoll, fail, accept, retry};
}

test('KWin delayed component reply survives failed snapshot polls before action enumeration', () => {
    const {root, calls, reply, failedPoll} = cleanupFixture();
    root.startKGlobalAccelCleanup();
    failedPoll();
    failedPoll();
    reply(['/component/aerogrid']);
    assert.deepEqual(calls.map(([id]) => id), ['cleanupGetCompCall', 'cleanupNamesCall']);
});

test('KWin delayed shortcut cleanup survives repeated failed reconnect snapshots', () => {
    const {root, calls, reply, failedPoll} = cleanupFixture();
    root.startKGlobalAccelCleanup();
    for (const [i, args] of cleanupReplies.entries()) {
        failedPoll();
        failedPoll();
        root.startKGlobalAccelCleanup();
        reply(args, i === 3 ? 'onFailed' : 'onFinished');
        assert.equal(calls.length, Math.min(i + 2, 5), 'failed polls cannot retire cleanup');
    }
    assert.deepEqual(calls, [
        ['cleanupGetCompCall', 'aerogrid'], ['cleanupNamesCall', 'default'],
        ['cleanupOwnerCall', ':1.43'], ['cleanupUnregCall', 'aerogrid', orphanA],
        ['cleanupUnregCall', 'aerogrid', orphanB],
    ]);
    assert.equal(root.cleanupRun, null);
});

test('KWin cleanup cannot dispatch destructive calls during an unresolved snapshot', () => {
    for (const result of ['failure', 'same epoch', 'replacement', 'superseded']) {
        for (const stage of [0, 1, 2, 3]) {
            const {root, calls, reply, fail, accept} = cleanupFixture();
            root.startKGlobalAccelCleanup();
            const replies = cleanupReplies;
            for (const args of replies.slice(0, stage)) reply(args);
            root.startPoll();
            reply(replies[stage]);
            assert.equal(calls.length, stage + 1, result);
            assert.ok(root.cleanupRun && !root.cleanupRun.pending, 'retain the paused continuation');
            if (result === 'failure') {
                fail();
                assert.equal(calls.length, stage + 2);
            } else {
                accept(result === 'superseded', result === 'replacement' ? 8 : 7);
                assert.equal(calls.length, stage + 1);
                assert.equal(root.cleanupRun, null);
            }
        }
    }
});

test('KWin reconnect then disconnect drains the original callback before a fresh cleanup', () => {
    for (const signal of ['onFinished', 'onFailed']) {
        for (const stage of [0, 1, 2, 3, 4]) {
            const {root, calls, reply, fail, accept} = cleanupFixture();
            root.startKGlobalAccelCleanup();
            const replies = cleanupReplies;
            for (const args of replies.slice(0, stage)) reply(args);
            root.startPoll();
            accept();
            root.startPoll();
            fail();
            root.startKGlobalAccelCleanup();
            assert.equal(calls.length, stage + 1);
            reply(replies[stage], signal);
            assert.equal(calls.length, stage + 2, 'drain starts only the queued fresh cleanup');
            assert.deepEqual(calls[stage + 1], ['cleanupGetCompCall', 'aerogrid']);
        }
    }
});

test('KWin disconnect cleanup stops issuing calls on a stale reply at every stage', () => {
    for (const reset of ['connected', 'epoch', 'accepted floor', 'superseded', 'destroy', 'none']) {
        for (const stage of [0, 1, 2, 3, 4]) {
            const {root, reply, calls, accept} = cleanupFixture();
            root.startKGlobalAccelCleanup();
            for (const [i, args] of cleanupReplies.entries()) {
                assert.equal(calls.length, i + 1);
                if (stage === i) {
                    if (reset === 'connected') root.connected = true;
                    if (reset === 'epoch') root.daemonEpoch++;
                    if (reset === 'accepted floor' || reset === 'superseded') {
                        root.startPoll();
                        accept(reset === 'superseded');
                    }
                    if (reset === 'destroy') root.lifetime.live = false;
                }
                reply(args, i === 3 ? 'onFailed' : 'onFinished');
                if (stage === i && reset !== 'none') {
                    if (reset === 'superseded') root.startKGlobalAccelCleanup();
                    assert.equal(calls.length, i + 1, `${reset} at ${i}`);
                    break;
                }
            }
            if (reset !== 'destroy') assert.equal(root.cleanupRun, null);
        }
    }
});

test('KWin only unregisters known dead owners, even after a lost replacement poll reply', () => {
    for (const result of [[true], [], [0], ['false'], [false, false], null]) {
        const {root, reply, calls, fail, retry} = cleanupFixture();
        root.recoveryAttempts = 3;
        root.startKGlobalAccelCleanup();
        reply(cleanupReplies[0]);
        reply([['mode-main-id-1', ':1.44:mode-main-id-1', `${scope}:1:mode-main-id-2`, replacement, orphanA]]);
        root.startPoll();
        reply(result, result ? 'onFinished' : 'onFailed');
        fail();
        reply([false]);
        reply([true]);
        assert.deepEqual(calls.slice(2), [['cleanupOwnerCall', ':1.44'], ['cleanupOwnerCall', ':1.43'],
            ['cleanupUnregCall', 'aerogrid', orphanA]]);
        assert.equal(retry.running, true, 'retry independent of window recovery budget');
        root.startPoll();
        retry.fire();
        assert.equal(calls.length, 5, 'wait for outstanding poll before starting');
        fail();
        reply(cleanupReplies[0]);
        reply([[replacement]]);
        reply([false]);
        assert.deepEqual(calls.at(-1), ['cleanupUnregCall', 'aerogrid', replacement]);
    }
});

test('KWin releases dead-owner actions for empty and multiline mode names', () => {
    const {root, reply, calls} = cleanupFixture();
    const names = ['', 'a\u2028b', 'a\u2029b', 'a\nb'].map((mode, i) =>
        `${scope}:1.43:mode-${mode}-id-${i}`);
    root.startKGlobalAccelCleanup();
    reply(cleanupReplies[0]);
    reply([[...names, `${scope}:1.43:mode-main-id-`, `${scope}:1.43:mode-main-id-2x`]]);
    assert.deepEqual(calls.at(-1), ['cleanupOwnerCall', ':1.43']);
    reply([false]);
    for (const name of names) {
        assert.deepEqual(calls.at(-1), ['cleanupUnregCall', 'aerogrid', name]);
        reply([true]);
    }
    assert.equal(calls.length, names.length + 3);
});

test('KWin discovers late orphans after an empty pass and cannot target a reused bus number', () => {
    const {root, reply, calls, failedPoll, retry} = cleanupFixture();
    root.recoveryAttempts = 3;
    root.startKGlobalAccelCleanup();
    reply(cleanupReplies[0]);
    reply([[]]);
    assert.equal(retry.running, true);
    failedPoll();
    retry.fire();
    reply(cleanupReplies[0]);
    reply([[orphanA]]);
    reply([false]);
    const newAction = orphanA.replace('a'.repeat(32), 'b'.repeat(32));
    assert.deepEqual(calls.at(-1), ['cleanupUnregCall', 'aerogrid', orphanA]);
    assert.ok(!calls.flat().includes(newAction));
});

test('KWin disconnect watchdog cannot clean up shortcuts or spend retries after reconnect', () => {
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
        runInNewContext(`(() => ${disconnectRestore})()`, {root});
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

test('KWin reconnect and immediate disconnect during recovery preserve the new hide and all three retries', () => {
    const windows = minimizeFixture();
    const {root, context} = fixture(windows);
    const timer = context.disconnectRestoreTimer;
    timer.restart = timer.start;
    const fail = runInNewContext(`(${poll.split('onFailed: ')[1].trim()})`, context);
    const recover = runInNewContext(`(() => ${disconnectRestore})`, context);
    function fire() {
        assert.equal(timer.running, true);
        timer.stop();
        recover();
    }
    let cleanups = 0;
    root.startKGlobalAccelCleanup = () => cleanups++;
    const a = windows.track('a'), b = windows.track('b');
    windows.hide('a', 'b');
    root.startPoll();
    fail();
    root.startPoll();
    const floor = root.snapshotFloor;
    const saved = root.hiddenSavedFlags.b;
    const attemptBeforeReconnect = root.windowSignals.b.attempt;
    // The outstanding snapshot succeeds inside the first native setter. The
    // next ordinary poll fails before that setter returns, at the same floor.
    a.afterWrite = () => {
        root.pollFinished([JSON.stringify({daemon_epoch: 7, seq: 1, superseded: false,
            resync_required: false, commands: [
                {type: 'UpdateRuntimeConfig', wm_active: true},
                {type: 'HideAndFocus', hides: [{internal_id: 'b', tx_gen: 1}]},
            ]})]);
        fail();
    };
    fire();
    assert.equal(root.snapshotFloor, floor);
    assert.equal(root.connected, false);
    assert.equal(root.wmActive, true);
    assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher], [false, true, true]);
    assert.notEqual(root.windowSignals.b.attempt, attemptBeforeReconnect);
    assert.equal(root.hiddenSavedFlags.b, saved);
    assert.equal(saved.hideGen, 1);
    assert.deepEqual([b.minimized, b.skipTaskbar, b.skipSwitcher], [true, true, true]);
    assert.equal(cleanups, 0);
    assert.equal(root.recoveryAttempts, 0);
    b.refuse = true;
    for (const attempt of [1, 2]) {
        fire();
        assert.equal(root.recoveryAttempts, attempt);
        assert.equal(root.hiddenSavedFlags.b, saved);
        assert.equal(b.minimized, true);
    }
    b.refuse = false;
    fire();
    assert.equal(root.recoveryAttempts, 3);
    assert.equal(timer.running, false);
    for (const win of [a, b]) {
        assert.deepEqual([win.minimized, win.skipTaskbar, win.skipSwitcher, win.skipPager], [false, false, false, true]);
    }
    assert.deepEqual(Object.keys(root.hiddenSavedFlags), []);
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
            root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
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
            root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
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

test('KWin priority changes only primary, preserving screen order and older API fallback', () => {
    const {root, workspace} = minimizeFixture();
    const a = {name: 'A', devicePixelRatio: 1};
    const b = {name: 'B', devicePixelRatio: 2};
    workspace.screens = [];
    const snapshot = () => Array.from(root.snapshotMonitors(), m => [m.id, m.name, m.scale_factor, m.is_primary]);
    assert.deepEqual(snapshot(), []);
    workspace.screens = [a, b];
    const fallback = [['kde-A', 'A', 1, true], ['kde-B', 'B', 2, false]];
    assert.deepEqual(snapshot(), fallback);
    for (const order of [[], [null], [{...b}], [{...b}, a]]) {
        workspace.screenOrder = order;
        assert.deepEqual(snapshot(), fallback);
    }
    workspace.screenOrder = [null, {...a}, b, a];
    assert.deepEqual(snapshot(), [['kde-A', 'A', 1, false], ['kde-B', 'B', 2, true]]);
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
        root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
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
            root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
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
                {internal_id: 'a', tx_gen: next, unhide: true, is_native_fullscreen: true},
            ]});
        },
    });
    root.executeCommand({type: 'RestoreAll', token: 46});
    assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false, false]);
    assert.equal(root.windowSignals.a.txGen, 2);
    assert.deepEqual(structuredClone(events.at(-1)), {type: 'RestoreSummary', token: 46, restored: 1, failed: 0, releases: {a: 1}});
    next = 5;
    root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
    root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 3}]});
    events.length = 0;
    root.executeCommand({type: 'ShowAndMove', ops: [{internal_id: 'a', tx_gen: 4, unhide: true, is_native_fullscreen: true}]});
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

function fixture({root = {}, modalOverlay = {visible: true}} = {}) {
    const sent = [];
    Object.assign(root, {
        connected: true, bridgeId: 'one', daemonEpoch: 7, batchSerial: 0, wmActive: true, focusFence: 0,
        pushFailCount: 0, inFlightBatch: '', pendingEvents: [{type: 'FullSnapshot'}],
        trackedWindows: {}, windowSignals: {}, latestFocusGen: 0, lifetime: {live: true}, snapshotMonitors: () => [],
    });
    const pushCall = {call() { sent.push(this.arguments[0]); }};
    const pollCall = {call() {}};
    const eventBatchTimer = {start() { this.running = true; }};
    const context = {root, pushCall, pollCall, eventBatchTimer, Qt: {callLater: fn => fn()},
        reconnectTimer: {start() { this.running = true; }},
        cleanupRetryTimer: {restart() { this.running = true; }, stop() { this.running = false; }},
        disconnectRestoreTimer: {start() { this.running = true; }, stop() { this.running = false; }},
        modalFocusTimer: {stop() {}}, modalOverlay};
    for (const name of ['flushEvents', 'startPoll', 'closeModalOverlay', 'recoveryFence', 'verifiedRelease', 'handlePollEnvelope', 'executeCommand',
        'applyShowMove', 'crossOutputStage', 'outputForFrame', 'queueEvent', 'affectsGrab', 'pollFailed',
        'isInternalOverlay', 'isModalOverlayWindow']) {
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

test('KWin reports a modal normal window as a dialog, not a title-rule candidate', () => {
    const {root, track} = minimizeFixture();
    const win = track('steam');
    Object.assign(win, {normalWindow: true, dialog: false, transient: false,
        resourceClass: 'steam', caption: 'Friends List', modal: true});
    assert.equal(root.snapshotWindow(win).dialog, true);
    win.modal = false;
    assert.equal(root.snapshotWindow(win).dialog, false);
});

test('KWin swaps the last two of seven tiles despite a 500px minimum (#351)', () => {
    const {root, track, events} = minimizeFixture();
    const origins = [0, 492, 984, 1476, 1967, 2458, 2949];
    const windows = origins.map((x, i) => {
        const win = track(String(i));
        win.moveable = win.resizeable = true;
        win.setMaximize = () => {};
        win.minSize = {width: i ? 500 : 509};
        let frame = {x, y: 539, width: win.minSize.width, height: 1394};
        Object.defineProperty(win, 'frameGeometry', {
            get: () => frame,
            set(rect) {
                // A refused resize can discard the accompanying move too.
                if (i !== 5 || rect.width >= win.minSize.width) {
                    frame = {...rect, width: Math.max(rect.width, win.minSize.width)};
                }
            },
        });
        return win;
    });
    root.executeCommand({type: 'ShowAndMove', ops: [6, 5].map(i => ({
        internal_id: String(i), tx_gen: 2, is_floating: false, unhide: false,
        target_rect: {x: origins[11 - i], y: 539, width: 491, height: 1394},
    }))});
    assert.deepEqual(windows.map(w => w.frameGeometry.x), [0, 492, 984, 1476, 1967, 2949, 2458]);
    assert.deepEqual(events.filter(e => e.type === 'FrameApplied').map(e =>
        [e.internal_id, e.observed_rect.x, e.observed_rect.width]), [['6', 2458, 500], ['5', 2949, 500]]);
});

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
            Object.defineProperty(a, setter, {get: () => setter === 'tile' ? {} : [], set: interrupt});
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

// --- TDD §8.3 #242: Guarded center-aligned cross-output ShowAndMove staging ---

const F_RED = {x: 8, y: 8, width: 628, height: 784};
const T_RED = {x: 1288, y: 8, width: 624, height: 384};
const P_RED = {x: 1286, y: -192, width: 628, height: 784};

function containsPoint(geometry, pt) {
    return geometry && Number.isFinite(geometry.x) && Number.isFinite(geometry.y)
        && Number.isFinite(geometry.width) && Number.isFinite(geometry.height)
        && geometry.width > 0 && geometry.height > 0
        && pt.x >= geometry.x && pt.x < geometry.x + geometry.width
        && pt.y >= geometry.y && pt.y < geometry.y + geometry.height;
}

function stagingFixture(customScreens) {
    const base = minimizeFixture();
    const {root, track, events, workspace} = base;
    const primary = {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1};
    const secondary = {name: 'DP-2', geometry: {x: 1280, y: 0, width: 640, height: 400}, devicePixelRatio: 2};
    const screenAtCalls = [];
    let active = null;
    let activeWrites = 0;
    Object.defineProperty(workspace, 'activeWindow', {
        configurable: true,
        get: () => active,
        set(value) { active = value; activeWrites++; },
    });
    workspace.raiseWindow = () => { throw Error('ShowAndMove must not raise windows'); };
    workspace.desktops = ['desk0'];
    workspace.screens = customScreens ?? [primary, secondary];
    workspace.screenAt = pt => {
        assert.equal(typeof pt, 'object', 'screenAt must receive Qt.point');
        assert.notEqual(pt, null, 'screenAt must receive non-null Qt.point');
        assert.ok(Number.isFinite(pt.x) && Number.isFinite(pt.y), 'screenAt point must be finite');
        screenAtCalls.push({x: pt.x, y: pt.y});
        return (workspace.screens || []).find(s => s && containsPoint(s.geometry, pt)) ?? null;
    };

    function managed(id, initialFrame = F_RED) {
        const win = track(id);
        let frame = {...initialFrame};
        let desktops = ['desk1'];
        let tile = 'left';
        let skipTaskbar = win.skipTaskbar;
        let skipSwitcher = win.skipSwitcher;
        let skipPager = win.skipPager;
        win.moveable = true;
        win.resizeable = true;
        win.fullScreen = false;
        win.move = false;
        win.resize = false;
        win.deleted = false;
        win.writes = [];
        win.trace = [];
        win.syncSignal = false;
        win.setFrame = r => { frame = {...r}; };
        win.afterWrite = value => {
            win.trace.push(`minimized:${value}`);
            win.onMinimized?.(value);
        };
        for (const [prop, get, set] of [
            ['skipTaskbar', () => skipTaskbar, v => { skipTaskbar = v; win.trace.push(`skipTaskbar:${v}`); win.onSkipTaskbar?.(v); }],
            ['skipSwitcher', () => skipSwitcher, v => { skipSwitcher = v; win.trace.push(`skipSwitcher:${v}`); win.onSkipSwitcher?.(v); }],
            ['skipPager', () => skipPager, v => { skipPager = v; win.trace.push(`skipPager:${v}`); win.onSkipPager?.(v); }],
            ['desktops', () => desktops, v => { desktops = v; win.trace.push('desktops'); win.onDesktops?.(v); }],
            ['tile', () => tile, v => { tile = v; win.trace.push('tile'); win.onTile?.(v); }],
            ['keepAbove', () => false, () => { throw Error('ShowAndMove must not alter stacking'); }],
        ]) {
            Object.defineProperty(win, prop, {configurable: true, get, set});
        }
        win.setMaximize = (h, v) => {
            win.trace.push(`setMaximize:${h},${v}`);
            win.onMaximize?.(h, v);
        };
        Object.defineProperty(win, 'frameGeometry', {
            configurable: true,
            get: () => frame,
            set(value) {
                const rect = {x: value.x, y: value.y, width: value.width, height: value.height};
                const index = win.writes.length;
                win.writes.push(rect);
                win.trace.push('frame');
                const mode = win.onFrameWrite?.(rect, index);
                if (mode === 'refuse' || mode === 'defer') return;
                frame = mode && typeof mode === 'object' ? {...mode} : rect;
                if (win.syncSignal) win.frameGeometryChanged.emit?.();
                win.afterFrameWrite?.(rect, index);
            },
        });
        return win;
    }

    const plain = v => JSON.parse(JSON.stringify(v));
    const move = ops => root.executeCommand({type: 'ShowAndMove', ops});
    const observed = id => events.filter(e => e.type === 'WindowGeometryObserved' && (!id || e.internal_id === id)).map(plain);
    const applied = id => events.filter(e => e.type === 'FrameApplied' && (!id || e.internal_id === id)).map(plain);
    const resetTrace = (...wins) => {
        for (const w of wins) {
            w.writes.length = 0;
            w.trace.length = 0;
        }
        events.length = 0;
        screenAtCalls.length = 0;
    };
    return {
        ...base, primary, secondary, managed, move, observed, applied, resetTrace, screenAtCalls,
        activeWrites: () => activeWrites,
    };
}

for (const fault of ['show', 'minimize']) {
    test(`KWin repair completes across a nested ${fault} without moving dirty frames`, () => {
        const fx = stagingFixture();
        const a = fx.managed('a');
        a.skipPager = false;
        fx.hide('a');
        a.onSkipTaskbar = () => { throw Error('interrupted'); };
        fx.show('a');
        fx.resetTrace(a);
        const move = tx_gen => fx.move([{internal_id: 'a', tx_gen, unhide: true, target_rect: T_RED}]);
        a.onSkipSwitcher = () => {
            if (fault === 'show') move(4);
            else {
                a.delay = true;
                a.minimized = true;
            }
        };
        move(3);
        assert.deepEqual(a.writes, []);
        assert.deepEqual(fx.applied('a'), []);
        assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false]);
        assert.equal(fx.root.outstandingRestores(), 0);
        assert.deepEqual(fx.events.filter(e => e.type === 'WindowStateChanged').map(e => e.is_minimized),
            fault === 'minimize' ? [true] : []);
    });
}

test('KWin movement permission cannot strand an owned release', () => {
    for (const fault of ['alreadyFullscreen', 'fullScreen', 'moveable', 'resizeable', 'move', 'resize']) {
        const fx = stagingFixture();
        const a = fx.managed('a');
        fx.hide('a');
        if (fault === 'alreadyFullscreen') a.fullScreen = true;
        else a.onMinimized = () => { a[fault] = !a[fault]; };
        fx.move([{internal_id: 'a', tx_gen: 2, unhide: true, target_rect: T_RED}]);
        assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher], [false, false, false], fault);
        assert.equal(fx.root.outstandingRestores(), 0, fault);
        assert.deepEqual(a.writes, [], fault);
        assert.deepEqual(fx.applied('a'), [], fault);
    }
});

test('KWin hide batches cannot outlive recovery or supersede a same-generation sibling move', () => {
    for (const fault of ['restore', 'disable', 'sibling']) {
        const fx = stagingFixture();
        const a = fx.managed('a'), b = fx.managed('b');
        a.onMinimized = value => {
            if (!value) return;
            if (fault === 'restore') fx.root.executeCommand({type: 'RestoreAll', token: 19});
            if (fault === 'disable') fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: false});
            if (fault === 'sibling') fx.move([{internal_id: 'b', tx_gen: 1, target_rect: T_RED}]);
        };
        fx.hide('a', 'b');
        assert.equal(b.minimized, false, fault);
        assert.equal(fx.root.hiddenSavedFlags.b, undefined, fault);
        assert.deepEqual(fx.events.filter(e => e.type === 'WindowHidden').map(e => e.internal_id),
            fault === 'sibling' ? ['a'] : [], fault);
    }
});

test('KWin disabled ordinary move cannot release an owned hide', () => {
    const fx = stagingFixture();
    const a = fx.managed('a');
    fx.hide('a');
    fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: false});
    fx.resetTrace(a);
    fx.move([{internal_id: 'a', tx_gen: 2, unhide: false, target_rect: T_RED}]);
    assert.equal(a.minimized, true);
    assert.deepEqual(a.trace, []);
    assert.deepEqual(fx.applied('a'), []);
});

test('KWin disabled bridge rejects stale hide commands after terminal restore', () => {
    const fx = stagingFixture();
    const a = fx.managed('a');
    fx.root.executeCommand({type: 'RestoreAll', token: 18});
    fx.resetTrace(a);
    fx.hide('a');
    assert.deepEqual(a.trace, []);
    assert.equal(fx.root.outstandingRestores(), 0);
});

test('KWin interrupted flag repair cannot start a cross-output move or certify release', () => {
    const fx = stagingFixture();
    const a = fx.managed('a');
    fx.hide('a');
    a.onSkipTaskbar = () => { throw Error('interrupted'); };
    fx.move([{internal_id: 'a', tx_gen: 2, unhide: true, target_rect: T_RED}]);
    assert.deepEqual(a.writes, []);
    assert.deepEqual(fx.applied('a'), []);
    assert.equal(fx.root.hiddenSavedFlags.a, undefined);
    a.onSkipTaskbar = null;
    fx.move([{internal_id: 'a', tx_gen: 3, unhide: true, target_rect: T_RED}]);
    assert.deepEqual(a.writes, [P_RED, T_RED]);
    assert.deepEqual(fx.applied('a').map(e => [e.tx_gen, e.restored_hide]), [[3, 1]]);
});

test('KWin cross-output release stops at epoch replacement and disabled proof never repositions', () => {
    for (const replace of [true, false]) {
        const fx = stagingFixture();
        const a = fx.managed('a');
        fx.root.daemonEpoch = 7;
        fx.hide('a');
        if (replace) a.afterFrameWrite = () => { fx.root.daemonEpoch++; };
        fx.move([{internal_id: 'a', tx_gen: 2, unhide: true, target_rect: T_RED}]);
        assert.deepEqual(a.writes, replace ? [P_RED] : [P_RED, T_RED]);
        assert.deepEqual(fx.applied('a').map(e => e.restored_hide), replace ? [] : [1]);
        fx.resetTrace(a);
        fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: false});
        fx.move([{internal_id: 'a', tx_gen: 3, unhide: true, target_rect: F_RED}]);
        assert.deepEqual(a.trace, []);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 3, observed_rect: replace ? P_RED : T_RED,
            ...(replace ? {} : {restored_hide: 1}),
        }]);
    }
});

test('KWin cross-output staging centers oversized, fractional and negative frames without hitting a third output', () => {
    // Canonical #242 red case with a third output below secondary, hidden restore, and post-unmaximize F.
    {
        const primary = {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1};
        const secondary = {name: 'DP-2', geometry: {x: 1280, y: 0, width: 640, height: 400}, devicePixelRatio: 2};
        const below = {name: 'DP-3', geometry: {x: 1280, y: 400, width: 640, height: 400}, devicePixelRatio: 1};
        const fx = stagingFixture([primary, secondary, below]);
        const a = fx.managed('a', {x: 0, y: 0, width: 1280, height: 800});
        a.skipPager = false;
        fx.hide('a');
        fx.resetTrace(a);
        a.onMaximize = () => a.setFrame(F_RED);
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.deepEqual(a.trace, [
            'minimized:false', 'skipTaskbar:false', 'skipSwitcher:false', 'skipPager:false',
            'desktops', 'tile', 'setMaximize:false,false', 'frame', 'frame',
        ]);
        assert.deepEqual(a.writes, [P_RED, T_RED]);
        assert.ok(fx.screenAtCalls.length >= 2);
        assert.equal(fx.screenAtCalls.some(pt => containsPoint(below.geometry, pt)), false);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 5, restored_hide: 1, observed_rect: T_RED,
        }]);
        assert.equal(fx.activeWrites(), 0);
    }
    // Fractional F and fractional target_rect: P keeps exact logical QRectF width/height and unrounded origin.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', {x: 10.5, y: 20.25, width: 627.5, height: 783.5});
        fx.move([{internal_id: 'a', tx_gen: 6, target_rect: {x: 1288.4, y: 8.4, width: 624.4, height: 384.4}}]);
        assert.deepEqual(a.writes, [
            {x: 1286.25, y: -191.75, width: 627.5, height: 783.5},
            T_RED,
        ]);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 6, observed_rect: T_RED,
        }]);
    }
    // Unrounded .5 stage keeps center at y=399.5 on secondary instead of rounding onto third output at y=400.
    {
        const primary = {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1};
        const secondary = {name: 'DP-2', geometry: {x: 1280, y: 0, width: 640, height: 400}, devicePixelRatio: 2};
        const below = {name: 'DP-3', geometry: {x: 1280, y: 400, width: 640, height: 400}, devicePixelRatio: 1};
        const fx = stagingFixture([primary, secondary, below]);
        const a = fx.managed('a', F_RED);
        const target = {x: 1288, y: 399, width: 624, height: 1};
        fx.move([{internal_id: 'a', tx_gen: 7, target_rect: target}]);
        assert.deepEqual(a.writes, [{x: 1286, y: 7.5, width: 628, height: 784}, target]);
        assert.equal(fx.screenAtCalls.some(pt => containsPoint(below.geometry, pt)), false);
    }
    // Negative monitor origins (both into and out of negative coordinate space).
    for (const [screens, start, target, expectedP] of [
        [
            [
                {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1},
                {name: 'DP-2', geometry: {x: -640, y: -400, width: 640, height: 400}, devicePixelRatio: 2},
            ],
            F_RED,
            {x: -632, y: -392, width: 624, height: 384},
            {x: -634, y: -592, width: 628, height: 784},
        ],
        [
            [
                {name: 'DP-1', geometry: {x: -1280, y: -200, width: 1280, height: 800}, devicePixelRatio: 1},
                {name: 'DP-2', geometry: {x: 0, y: 0, width: 640, height: 400}, devicePixelRatio: 2},
            ],
            {x: -1272, y: -192, width: 628, height: 784},
            {x: 8, y: 8, width: 624, height: 384},
            {x: 6, y: -192, width: 628, height: 784},
        ],
    ]) {
        const fx = stagingFixture(screens);
        const a = fx.managed('a', start);
        fx.move([{internal_id: 'a', tx_gen: 8, target_rect: target}]);
        assert.deepEqual(a.writes, [expectedP, target]);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 8, observed_rect: target,
        }]);
    }
});

test('KWin staging eligibility disqualifies same output, unchanged size or position, invalid rects and preserves special paths', () => {
    const ordinaryCases = [
        ['same output', F_RED, {x: 100, y: 100, width: 400, height: 300}],
        ['unchanged size', {x: 8, y: 8, width: 624, height: 384}, T_RED],
        ['unchanged position across outputs', {x: 1000, y: 100, width: 800, height: 600}, {x: 1000, y: 100, width: 400, height: 600}],
        ['zero width F', {x: 8, y: 8, width: 0, height: 784}, T_RED],
        ['negative height F', {x: 8, y: 8, width: 628, height: -10}, T_RED],
        ['NaN coordinate F', {x: Number.NaN, y: 8, width: 628, height: 784}, T_RED],
        ['Infinity coordinate F', {x: Number.POSITIVE_INFINITY, y: 8, width: 628, height: 784}, T_RED],
        ['zero width T', F_RED, {x: 1288, y: 8, width: 0, height: 384}, {x: 1288, y: 8, width: 1, height: 384}],
    ];
    for (const [label, start, target, expectedWrite = target] of ordinaryCases) {
        const screens = label === 'unchanged position across outputs'
            ? [
                {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1},
                {name: 'DP-2', geometry: {x: 1280, y: 0, width: 1280, height: 800}, devicePixelRatio: 1},
            ]
            : undefined;
        const fx = stagingFixture(screens);
        const a = fx.managed('a', start);
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: target}]);
        assert.deepEqual(a.writes, [expectedWrite], label);
        assert.equal(fx.applied('a').length, 1, label);
    }
    // Post-unmaximize F disqualifies staging when unmaximize already matches target size or output.
    for (const postMax of [{x: 8, y: 8, width: 624, height: 384}, {x: 1300, y: 10, width: 628, height: 784}]) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.onMaximize = () => a.setFrame(postMax);
        fx.move([{internal_id: 'a', tx_gen: 3, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [T_RED]);
        assert.equal(fx.applied('a').length, 1);
    }
    // Preserved fullscreen restore-only path.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.fullScreen = true;
        fx.hide('a');
        fx.resetTrace(a);
        fx.move([{internal_id: 'a', tx_gen: 4, is_native_fullscreen: true, target_rect: T_RED}]);
        assert.deepEqual(a.writes, []);
        assert.equal(a.trace.some(step => step === 'tile' || step.startsWith('setMaximize')), false);
        assert.equal(a.minimized, false);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 4, restored_hide: 1, observed_rect: F_RED,
        }]);
    }
    // Preserved move-only path (moveable && !resizeable) and immovable window (!moveable).
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.resizeable = false;
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.equal(a.trace.some(step => step === 'tile' || step.startsWith('setMaximize')), false);
        assert.deepEqual(a.writes, [{x: 1288, y: 8, width: 628, height: 784}]);
        assert.equal(fx.applied('a').length, 1);

        const b = fx.managed('b', F_RED);
        b.moveable = false;
        fx.move([{internal_id: 'b', tx_gen: 6, target_rect: T_RED}]);
        assert.deepEqual(b.writes, []);
        assert.equal(b.trace.some(step => step === 'tile' || step.startsWith('setMaximize')), false);
    }
});

test('KWin output proof rejects gaps, overlaps, outer boundaries and missing, throwing or stale screenAt', () => {
    // Half-open containment: left/top inclusive (1280, 0) belongs solely to secondary; outer edges excluded.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        const edgeTarget = {x: 1270, y: -10, width: 20, height: 20}; // center (1280, 0)
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: edgeTarget}]);
        assert.deepEqual(a.writes, [{x: 966, y: -392, width: 628, height: 784}, edgeTarget]);
    }
    for (const outerTarget of [
        {x: 1910, y: 100, width: 20, height: 20}, // center (1920, 110) on right edge
        {x: 1500, y: 390, width: 20, height: 20}, // center (1510, 400) on bottom edge
    ]) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: outerTarget}]);
        assert.deepEqual(a.writes, [outerTarget]);
    }
    // With a third output below, center (1600, 400) belongs solely to the third output.
    {
        const primary = {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1};
        const secondary = {name: 'DP-2', geometry: {x: 1280, y: 0, width: 640, height: 400}, devicePixelRatio: 2};
        const below = {name: 'DP-3', geometry: {x: 1280, y: 400, width: 640, height: 400}, devicePixelRatio: 1};
        const fx = stagingFixture([primary, secondary, below]);
        const targetOnBelow = {x: 1500, y: 350, width: 200, height: 100}; // center (1600, 400)
        const fromPrimary = fx.managed('a', F_RED);
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: targetOnBelow}]);
        assert.deepEqual(fromPrimary.writes, [{x: 1286, y: 8, width: 628, height: 784}, targetOnBelow]);
        const fromBelow = fx.managed('b', {x: 1300, y: 450, width: 500, height: 300});
        fx.move([{internal_id: 'b', tx_gen: 3, target_rect: targetOnBelow}]);
        assert.deepEqual(fromBelow.writes, [targetOnBelow]);
    }
    // Gaps (even when screenAt returns nearest screen) and overlaps (ambiguous containment).
    for (const [label, screens, start, target, nearest] of [
        [
            'F center in gap',
            [
                {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1},
                {name: 'DP-2', geometry: {x: 1400, y: 0, width: 640, height: 400}, devicePixelRatio: 2},
            ],
            {x: 1000, y: 100, width: 680, height: 600}, // center (1340, 400) in [1280, 1400)
            {x: 1408, y: 8, width: 624, height: 384},
            true,
        ],
        [
            'T center in gap',
            [
                {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1},
                {name: 'DP-2', geometry: {x: 1400, y: 0, width: 640, height: 400}, devicePixelRatio: 2},
            ],
            F_RED,
            {x: 1290, y: 8, width: 100, height: 384}, // center (1340, 200) in gap
            true,
        ],
        [
            'F center in overlap',
            [
                {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1},
                {name: 'DP-2', geometry: {x: 1000, y: 0, width: 640, height: 400}, devicePixelRatio: 2},
            ],
            {x: 900, y: 50, width: 400, height: 300}, // center (1100, 200) in both
            {x: 1300, y: 8, width: 300, height: 200},
            false,
        ],
        [
            'T center in overlap',
            [
                {name: 'DP-1', geometry: {x: 0, y: 0, width: 1280, height: 800}, devicePixelRatio: 1},
                {name: 'DP-2', geometry: {x: 1000, y: 0, width: 640, height: 400}, devicePixelRatio: 2},
            ],
            F_RED,
            {x: 1050, y: 50, width: 100, height: 300}, // center (1100, 200) in both
            false,
        ],
    ]) {
        const fx = stagingFixture(screens);
        if (nearest) fx.workspace.screenAt = () => screens[1];
        const a = fx.managed('a', start);
        fx.move([{internal_id: 'a', tx_gen: 4, target_rect: target}]);
        assert.deepEqual(a.writes, [target], label);
        assert.equal(fx.applied('a').length, 1, label);
    }
    // Missing, throwing, null, stale-cloned and mismatched screenAt, invalid screens, and topology loss during setMaximize.
    for (const fault of ['missing', 'throw', 'null', 'staleClone', 'wrongScreen', 'invalidGeom', 'screensThrow', 'lostInMax']) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        if (fault === 'missing') delete fx.workspace.screenAt;
        else if (fault === 'throw') fx.workspace.screenAt = () => { throw Error('boom'); };
        else if (fault === 'null') fx.workspace.screenAt = () => null;
        else if (fault === 'staleClone') {
            fx.workspace.screenAt = pt => containsPoint(fx.primary.geometry, pt)
                ? fx.primary : {...fx.secondary};
        } else if (fault === 'wrongScreen') {
            fx.workspace.screenAt = () => fx.primary;
        } else if (fault === 'invalidGeom') {
            fx.workspace.screens = [fx.primary, {name: 'DP-2', geometry: {x: 1280, y: 0, width: 0, height: 400}}];
        } else if (fault === 'screensThrow') {
            Object.defineProperty(fx.workspace, 'screens', {get() { throw Error('screens-boom'); }});
        } else if (fault === 'lostInMax') {
            a.onMaximize = () => { fx.workspace.screens = []; };
        }
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [T_RED], fault);
        assert.equal(fx.applied('a').length, 1, fault);
    }
});

function pulseFixture(delta = 18, reverse = false) {
    const fx = stagingFixture();
    fx.secondary.devicePixelRatio = 1;
    fx.secondary.geometry = {...fx.primary.geometry, x: 1280};
    const left = {...F_RED, x: 644};
    const right = {...F_RED, x: 1288, width: 628 + delta};
    const [start, target] = reverse ? [right, left] : [left, right];
    const pulse = {...start, x: reverse ? 1248 : 684};
    const win = fx.managed('m', start);
    fx.workspace.activeWindow = fx.managed('control');
    win.syncSignal = true;
    const move = (extra = {}) => fx.move([{internal_id: 'm', tx_gen: 25, unhide: false,
        is_floating: false, target_rect: target, ...extra}]);
    return {...fx, win, start, pulse, target, move};
}

test('KWin small occupied moves damage the idle output but wait for GTK at the source', () => {
    for (const reverse of [false, true]) for (const delta of [1, 2, 18]) {
        const fx = pulseFixture(delta, reverse);
        const {win, start, pulse, target} = fx;
        win.onFrameWrite = r => r.width === target.width ? 'defer' : undefined;
        fx.move();
        assert.deepEqual(win.writes, [pulse, start, target]);
        assert.equal(fx.activeWrites(), 1);
        assert.deepEqual(fx.observed(), []);
        assert.deepEqual(fx.applied(), [{type: 'FrameApplied', internal_id: 'm',
            tx_gen: 25, observed_rect: start}]);
        win.setFrame(target);
        win.frameGeometryChanged.emit();
        assert.deepEqual(fx.observed().map(e => [e.tx_gen, e.rect]), [[25, target]]);
    }
});

test('KWin damage pulse cannot settle an adjusted frame, including across same-gen replay', () => {
    for (const step of [0, 1]) {
        const fx = pulseFixture(1);
        const {win, start, target} = fx;
        const adjusted = {...target, width: start.width};
        win.onFrameWrite = (_, index) => index === step ? adjusted : undefined;
        fx.move();
        assert.equal(win.writes.length, step + 1);
        assert.deepEqual(fx.applied(), []);
        win.frameGeometryChanged.emit();
        win.onMaximize = () => win.frameGeometryChanged.emit();
        fx.move();
        assert.deepEqual(fx.observed().map(e => [e.tx_gen, e.rect]),
            [[0, adjusted], [0, adjusted], [0, adjusted], [25, target]]);
        assert.deepEqual(fx.applied().map(e => e.observed_rect), [target]);
    }
});

test('KWin refused return reports the stranded source-centered frame without a receipt', () => {
    const fx = pulseFixture(2);
    fx.win.onFrameWrite = (_, index) => index === 1 ? 'refuse' : undefined;
    fx.move();
    assert.deepEqual(fx.win.writes, [fx.pulse, fx.start]);
    assert.deepEqual(fx.applied(), []);
    assert.deepEqual(fx.observed().map(e => [e.tx_gen, e.rect]), [[25, fx.pulse]]);
});

test('KWin a deferred retry cannot credit an unchanged near-target pulse adjustment', () => {
    const fx = pulseFixture(2);
    const {win, start, target} = fx;
    const adjusted = {...target, width: start.width};
    win.onFrameWrite = () => adjusted;
    fx.move();
    win.moveable = false;
    fx.move();
    win.moveable = true;
    win.resizeable = false;
    fx.move();
    win.resizeable = true;
    fx.move({tx_gen: 26});
    win.frameGeometryChanged.emit();
    assert.deepEqual(fx.applied(), []);
    assert.deepEqual(fx.observed().map(e => e.tx_gen), [0, 0, 0, 0]);
    win.setFrame(target);
    win.frameGeometryChanged.emit();
    assert.deepEqual(fx.observed().at(-1).rect, target);
    assert.equal(fx.observed().at(-1).tx_gen, 26);
});

test('KWin a focus change during the pulse does not strand the window or steal focus back', () => {
    const fx = pulseFixture();
    fx.win.afterFrameWrite = (_, index) => {
        if (index === 0) fx.workspace.activeWindow = fx.win;
    };
    fx.move();
    assert.deepEqual(fx.win.writes, [fx.pulse, fx.start, fx.target]);
    assert.equal(fx.workspace.activeWindow, fx.win);
    assert.equal(fx.activeWrites(), 2);
});

test('KWin pulse stops between writes on reentry, gesture, scale or authority change', () => {
    for (const step of [0, 1]) for (const fault of ['gesture', 'scale', 'disable', 'floor', 'throw', 'successor']) {
        const fx = pulseFixture();
        const {win, root, target} = fx;
        const next = {...target, x: 24, width: 500};
        win.afterFrameWrite = (_, index) => {
            if (index !== step) return;
            if (fault === 'gesture') {
                win.interactiveMoveResizeStarted.emit();
                win.interactiveMoveResizeFinished.emit();
            } else if (fault === 'scale') fx.secondary.devicePixelRatio = 2;
            else if (fault === 'disable') root.wmActive = false;
            else if (fault === 'floor') root.snapshotFloor++;
            else if (fault === 'throw') throw Error('setter');
            else fx.move({target_rect: next});
        };
        fx.move();
        const expected = [fx.pulse, fx.start].slice(0, step + 1);
        if (fault === 'successor') expected.push(next);
        assert.deepEqual(win.writes, expected, fault);
        assert.deepEqual(fx.applied().map(e => e.observed_rect), fault === 'successor' ? [next] : [], fault);
        if (fault === 'gesture') assert.deepEqual(fx.events.map(e => e.type), ['UserDragStarted', 'UserDragEnded']);
    }
});

test('KWin damage pulse requires a visible unfocused tiled move on adjacent integral 1x outputs', () => {
    for (const fault of ['sameSize', 'focus', 'gap', 'scale', 'fraction', 'unhide', 'floating']) {
        const fx = pulseFixture(fault === 'sameSize' ? 0 : 2);
        if (fault === 'focus') fx.workspace.activeWindow = fx.win;
        if (fault === 'gap') fx.secondary.geometry.x++;
        if (fault === 'scale') fx.primary.devicePixelRatio = 1.25;
        if (fault === 'fraction') fx.win.setFrame({...fx.start, x: 644.5});
        fx.move({is_floating: fault === 'floating', unhide: fault === 'unhide'});
        assert.deepEqual(fx.win.writes, [fx.target], fault);
    }
    // Thin unfocused window (width >= 128, height <= 19) with collapsed target height 0 must not pulse.
    {
        const fx = pulseFixture(0);
        fx.win.setFrame({x: 644, y: 8, width: 628, height: 18});
        fx.move({target_rect: {x: 1288, y: 8, width: 628, height: 0}});
        assert.deepEqual(fx.win.writes, [{x: 1288, y: 8, width: 628, height: 1}], 'zeroHeightTarget');
    }
});

test('KWin minimum width cannot authorize staging a zero-width request (#351)', () => {
    const fx = stagingFixture();
    const a = fx.managed('a');
    a.minSize = {width: 500};
    fx.move([{internal_id: 'a', tx_gen: 2, target_rect: {...T_RED, width: 0}}]);
    assert.deepEqual(a.writes, [{...T_RED, width: 500}]);
});

test('KWin staging checks both the original and minimum-adjusted width (#351)', () => {
    for (const [width, minimum, expected] of [
        [624, 649.5, 650], // A new minimum must not make the old size look unsettled.
        [650, 650, 650], // The effective move needs no resize.
        [624, Infinity, 624],
        [624, 500, 624],
    ]) {
        const fx = stagingFixture();
        const a = fx.managed('a', {x: 8, y: 8, width, height: 384});
        a.minSize = {width: minimum};
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [{...T_RED, width: expected}]);
    }
});

test('KWin destination staging requires a strict rounded size delta greater than 18', () => {
    for (const [label, start, shouldStage] of [
        ['width delta 1', {x: 8, y: 8, width: 625, height: 384}, false],
        ['width delta 2', {x: 8, y: 8, width: 626, height: 384}, false],
        ['width delta 3', {x: 8, y: 8, width: 627, height: 384}, false],
        ['width delta 18', {x: 8, y: 8, width: 642, height: 384}, false],
        ['height delta 18', {x: 8, y: 8, width: 624, height: 402}, false],
        ['both deltas 18', {x: 8, y: 8, width: 642, height: 402}, false],
        ['raw 18.4 rounds to 18', {x: 8, y: 8, width: 642.4, height: 384}, false],
        // round(605.5) = 606, unlike rounding the absolute delta 18.5 to 19.
        ['grow tie rounds dimensions first', {x: 8, y: 8, width: 605.5, height: 384}, false],
        ['width shrink delta 19', {x: 8, y: 8, width: 643, height: 384}, true],
        ['width grow delta 19', {x: 8, y: 8, width: 605, height: 384}, true],
        ['height shrink delta 19', {x: 8, y: 8, width: 624, height: 403}, true],
        ['height grow delta 19', {x: 8, y: 8, width: 624, height: 365}, true],
        ['raw 18.6 rounds to 19', {x: 8, y: 8, width: 642.6, height: 384}, true],
    ]) {
        const fx = stagingFixture();
        const a = fx.managed('a', start);
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: T_RED}]);
        const expectedP = {
            x: T_RED.x + (T_RED.width - start.width) / 2,
            y: T_RED.y + (T_RED.height - start.height) / 2,
            width: start.width,
            height: start.height,
        };
        assert.deepEqual(a.writes, shouldStage ? [expectedP, T_RED] : [T_RED], label);
        assert.equal(fx.applied('a').length, 1, label);
    }
});

test('KWin staging suppresses only matching synchronous P echo while delivering adjusted, sibling, successor, gesture and async callbacks', () => {
    // Sync exact P suppressed; pre-write setMaximize carries old tx_gen; final T signal and post-return async P delivered.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: F_RED}]);
        fx.resetTrace(a);
        a.syncSignal = true;
        a.onMaximize = () => a.frameGeometryChanged.emit();
        fx.move([{internal_id: 'a', tx_gen: 7, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED, T_RED]);
        assert.deepEqual(fx.observed('a').map(e => [e.tx_gen, e.rect]), [
            [2, F_RED],
            [7, T_RED],
        ]);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 7, observed_rect: T_RED,
        }]);
        // Async callback at P after ShowAndMove returns proves marker cleanup and no async muting.
        a.setFrame(P_RED);
        a.frameGeometryChanged.emit();
        assert.deepEqual(fx.observed('a').at(-1), {
            type: 'WindowGeometryObserved', internal_id: 'a', tx_gen: 7, rect: P_RED, left_mouse_down: false,
        });
    }
    // Exact fractional P synchronous echo is suppressed; authority loss inside P stops suppression immediately.
    {
        const fx = stagingFixture();
        const fracF = {x: 10.5, y: 20.25, width: 627.5, height: 783.5};
        const fracP = {x: 1286.25, y: -191.75, width: 627.5, height: 783.5};
        const a = fx.managed('a', fracF);
        a.syncSignal = true;
        fx.move([{internal_id: 'a', tx_gen: 7, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [fracP, T_RED]);
        assert.deepEqual(fx.observed('a').map(e => [e.tx_gen, e.rect]), [[7, T_RED]]);

        const b = fx.managed('b', F_RED);
        b.syncSignal = true;
        b.afterFrameWrite = (_r, i) => {
            if (i !== 0) return;
            fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: false});
            fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
            b.frameGeometryChanged.emit();
        };
        fx.move([{internal_id: 'b', tx_gen: 7, target_rect: T_RED}]);
        assert.deepEqual(b.writes, [P_RED]);
        assert.deepEqual(fx.applied('b'), []);
        assert.deepEqual(fx.observed('b').map(e => [e.tx_gen, e.rect]), [[7, P_RED]]);
    }
    // Adjusted/clamped synchronous P callback is NOT suppressed.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        const clamped = {x: P_RED.x + 1, y: 0, width: P_RED.width, height: P_RED.height};
        a.syncSignal = true;
        a.onFrameWrite = (_r, i) => i === 0 ? clamped : undefined;
        fx.move([{internal_id: 'a', tx_gen: 8, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED, T_RED]);
        assert.deepEqual(fx.observed('a').map(e => [e.tx_gen, e.rect]), [
            [8, clamped],
            [8, T_RED],
        ]);
    }
    // External change after exact P inside the P setter is NOT suppressed.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        const external = {x: 1300, y: 12, width: 628, height: 784};
        a.syncSignal = true;
        a.afterFrameWrite = (_r, i) => {
            if (i === 0) {
                a.setFrame(external);
                a.frameGeometryChanged.emit();
            }
        };
        fx.move([{internal_id: 'a', tx_gen: 9, target_rect: T_RED}]);
        assert.deepEqual(fx.observed('a').map(e => [e.tx_gen, e.rect]), [
            [9, external],
            [9, T_RED],
        ]);
    }
    // Sibling emitting frameGeometryChanged at identical rect P during a's P setter is never muted.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        const b = fx.managed('b', P_RED);
        a.syncSignal = true;
        a.afterFrameWrite = (_r, i) => { if (i === 0) b.frameGeometryChanged.emit(); };
        fx.move([{internal_id: 'a', tx_gen: 10, target_rect: T_RED}]);
        assert.deepEqual(fx.observed('b').map(e => [e.tx_gen, e.rect]), [[0, P_RED]]);
        assert.deepEqual(fx.observed('a').map(e => [e.tx_gen, e.rect]), [[10, T_RED]]);
    }
    // Successor replacing a during a's P setter with rect P is never muted, and outer a stops before T.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.syncSignal = true;
        a.afterFrameWrite = (_r, i) => {
            if (i !== 0) return;
            fx.root.disconnectWindow('a');
            delete fx.root.trackedWindows.a;
            const successor = fx.managed('a', P_RED);
            successor.frameGeometryChanged.emit();
        };
        fx.move([{internal_id: 'a', tx_gen: 11, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED]);
        assert.deepEqual(fx.applied('a'), []);
        assert.deepEqual(fx.observed('a').map(e => [e.tx_gen, e.rect]), [[0, P_RED]]);
    }
    // Active gesture during P setter is never muted (even at rect P) and aborts T.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.onFrameWrite = (_r, i) => {
            if (i === 0) a.move = true;
        };
        a.syncSignal = true;
        fx.move([{internal_id: 'a', tx_gen: 12, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED]);
        assert.deepEqual(fx.applied('a'), []);
        assert.deepEqual(fx.observed('a'), [{
            type: 'WindowGeometryObserved', internal_id: 'a', tx_gen: 12, rect: P_RED, left_mouse_down: true,
        }]);
    }
});

test('KWin staging handles deferred commits, setter refusal and throwing setters with marker cleanup', () => {
    // Deferred T commit: FrameApplied reports actual live readback P, marker is cleared, later async P and T both deliver.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.syncSignal = true;
        a.onFrameWrite = (_r, i) => i === 1 ? 'defer' : undefined;
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED, T_RED]);
        assert.deepEqual(fx.observed('a'), []);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 5, observed_rect: P_RED,
        }]);
        a.frameGeometryChanged.emit();
        a.setFrame(T_RED);
        a.frameGeometryChanged.emit();
        assert.deepEqual(fx.observed('a').map(e => [e.tx_gen, e.rect]), [
            [5, P_RED],
            [5, T_RED],
        ]);
    }
    // Setter refusal: both P and T refused -> FrameApplied reports actual F; sync signal at F during P is delivered.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.onFrameWrite = (_r, i) => {
            if (i === 0) a.frameGeometryChanged.emit();
            return 'refuse';
        };
        fx.move([{internal_id: 'a', tx_gen: 6, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED, T_RED]);
        assert.deepEqual(fx.observed('a').map(e => [e.tx_gen, e.rect]), [[6, F_RED]]);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 6, observed_rect: F_RED,
        }]);
    }
    // Setter refusal on P only: T still runs and reports T.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.onFrameWrite = (_r, i) => i === 0 ? 'refuse' : undefined;
        fx.move([{internal_id: 'a', tx_gen: 7, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED, T_RED]);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 7, observed_rect: T_RED,
        }]);
    }
    // Throwing setters (desktops, tile, setMaximize, P, T): stop only that attempt, no rollback/receipt/WindowGone, sibling runs, marker clears.
    for (const where of ['desktops', 'tile', 'setMaximize', 'P', 'T']) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        const b = fx.managed('b', {x: 20, y: 20, width: 300, height: 300});
        const bTarget = {x: 40, y: 40, width: 320, height: 320};
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: F_RED}]);
        if (where === 'tile') a.tile = 'left'; // The setup move can detach the original tile.
        fx.resetTrace(a, b);
        if (where === 'desktops') a.onDesktops = () => { throw Error('desk-throw'); };
        else if (where === 'tile') a.onTile = () => { throw Error('tile-throw'); };
        else if (where === 'setMaximize') {
            a.onMaximize = () => { throw Error('max-throw'); };
        } else if (where === 'P') {
            a.onFrameWrite = (r, i) => {
                if (i === 0) { a.setFrame(r); throw Error('p-throw'); }
            };
        } else {
            a.onFrameWrite = (_r, i) => {
                if (i === 1) throw Error('t-throw');
            };
        }
        fx.move([
            {internal_id: 'a', tx_gen: 8, target_rect: T_RED},
            {internal_id: 'b', tx_gen: 8, target_rect: bTarget},
        ]);
        const preFrame = where === 'desktops' || where === 'tile' || where === 'setMaximize';
        assert.deepEqual(a.writes, preFrame ? [] : where === 'P' ? [P_RED] : [P_RED, T_RED], where);
        assert.deepEqual(fx.applied('a'), [], where);
        assert.equal(fx.events.some(e => e.type === 'WindowGone'), false, where);
        assert.deepEqual(b.writes, [bTarget], where);
        assert.deepEqual(fx.applied('b'), [{
            type: 'FrameApplied', internal_id: 'b', tx_gen: 8, observed_rect: bTarget,
        }], where);
        if (preFrame) {
            a.frameGeometryChanged.emit();
            assert.equal(fx.observed('a').at(-1).tx_gen, 2, where);
        } else {
            assert.deepEqual(a.frameGeometry, P_RED, where);
            a.frameGeometryChanged.emit();
            assert.deepEqual(fx.observed('a').at(-1), {
                type: 'WindowGeometryObserved', internal_id: 'a', tx_gen: 8, rect: P_RED, left_mouse_down: false,
            }, where);
        }
    }
});

test('KWin same-generation nested show and hide invalidate outer attempts without restoring old tokens', () => {
    const T_INNER_PRIMARY = {x: 16, y: 16, width: 500, height: 300};
    const T_INNER_SECONDARY = {x: 1300, y: 20, width: 500, height: 300};

    // Sequential same-generation replay is accepted.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_INNER_SECONDARY}]);
        assert.deepEqual(a.frameGeometry, T_INNER_SECONDARY);
        assert.deepEqual(fx.applied('a').map(e => [e.tx_gen, e.observed_rect]), [
            [5, T_RED],
            [5, T_INNER_SECONDARY],
        ]);
    }

    // Nested same-generation ShowAndMove across all mutation boundaries (both same initial txGen and lower initial txGen).
    for (const initialGen of [0, 5]) {
        for (const boundary of ['restore', 'skipTaskbar', 'desktops', 'tile', 'setMaximize', 'P', 'T']) {
            const fx = stagingFixture();
            const a = fx.managed('a', F_RED);
            if (initialGen > 0) {
                fx.move([{internal_id: 'a', tx_gen: initialGen, target_rect: F_RED}]);
            }
            if (boundary === 'restore' || boundary === 'skipTaskbar') {
                fx.root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: initialGen || 1}]});
            }
            if (boundary === 'tile') a.tile = 'left'; // The setup move can detach the original tile.
            fx.resetTrace(a);
            a.syncSignal = true;
            let fired = false;
            const nestedTarget = boundary === 'P' ? T_INNER_PRIMARY : T_INNER_SECONDARY;
            const inject = () => {
                if (fired) return;
                fired = true;
                fx.move([{internal_id: 'a', tx_gen: 5, target_rect: nestedTarget}]);
                if (boundary === 'P') {
                    // Outer lost ownership; emitting at P_RED while still inside outer's P setter must NOT be muted.
                    a.setFrame(P_RED);
                    a.frameGeometryChanged.emit();
                    a.setFrame(nestedTarget);
                }
            };
            if (boundary === 'restore') a.onMinimized = value => { if (!value) inject(); };
            else if (boundary === 'skipTaskbar') a.onSkipTaskbar = () => inject();
            else if (boundary === 'desktops') a.onDesktops = inject;
            else if (boundary === 'tile') a.onTile = inject;
            else if (boundary === 'setMaximize') a.onMaximize = inject;
            else if (boundary === 'P') a.afterFrameWrite = (_r, i) => { if (i === 0) inject(); };
            else if (boundary === 'T') a.afterFrameWrite = (_r, i) => { if (i === 1) inject(); };

            fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
            assert.deepEqual(a.frameGeometry, nestedTarget, `${initialGen}:${boundary}`);
            assert.deepEqual(fx.applied('a'), [{
                type: 'FrameApplied', internal_id: 'a', tx_gen: 5, observed_rect: nestedTarget,
                ...(['restore', 'skipTaskbar'].includes(boundary) ? {restored_hide: initialGen || 1} : {}),
            }], `${initialGen}:${boundary}`);
            if (boundary === 'P') {
                assert.ok(fx.observed('a').some(e => e.tx_gen === 5 && e.rect.x === P_RED.x && e.rect.y === P_RED.y),
                    `${initialGen}:${boundary} stale P marker muted signal`);
            }
        }
    }

    // Nested same-generation HideAndFocus across boundaries (inheriting original skip flags during release).
    for (const boundary of ['restore', 'skipTaskbar', 'desktops', 'tile', 'setMaximize', 'P', 'T']) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.skipPager = false;
        if (boundary === 'restore' || boundary === 'skipTaskbar') {
            fx.root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 5}]});
        } else {
            fx.move([{internal_id: 'a', tx_gen: 5, target_rect: F_RED}]);
        }
        if (boundary === 'tile') a.tile = 'left'; // The setup move can detach the original tile.
        fx.resetTrace(a);
        let fired = false;
        const inject = () => {
            if (fired) return;
            fired = true;
            fx.root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 5}]});
        };
        if (boundary === 'restore') a.onMinimized = value => { if (!value) inject(); };
        else if (boundary === 'skipTaskbar') a.onSkipTaskbar = () => inject();
        else if (boundary === 'desktops') a.onDesktops = inject;
        else if (boundary === 'tile') a.onTile = inject;
        else if (boundary === 'setMaximize') a.onMaximize = inject;
        else if (boundary === 'P') a.afterFrameWrite = (_r, i) => { if (i === 0) inject(); };
        else if (boundary === 'T') a.afterFrameWrite = (_r, i) => { if (i === 1) inject(); };

        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.deepEqual(fx.applied('a'), [], boundary);
        assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [true, true, true, true], boundary);
        if (boundary === 'P') assert.deepEqual(a.writes, [P_RED], boundary);
        else if (boundary !== 'T') assert.deepEqual(a.writes, [], boundary);
        assert.equal(fx.root.restoreAllHiddenSync(), 1, boundary);
        assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false, false], boundary);
    }

    // Nested same-gen HideAndFocus immediately externally unminimized inside P still invalidates outer via op token.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.afterFrameWrite = (_r, i) => {
            if (i !== 0) return;
            fx.root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 5}]});
            a.minimized = false;
        };
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED]);
        assert.deepEqual(fx.applied('a'), []);
    }

    // Sibling invalidated by same-generation nested show or hide during earlier sibling's P setter.
    for (const kind of ['show', 'hide']) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        const b = fx.managed('b', {x: 20, y: 20, width: 300, height: 300});
        const bOuter = {x: 60, y: 60, width: 340, height: 340};
        const bInner = {x: 80, y: 80, width: 360, height: 360};
        fx.move([{internal_id: 'b', tx_gen: 5, target_rect: b.frameGeometry}]);
        fx.resetTrace(a, b);
        a.afterFrameWrite = (_r, i) => {
            if (i !== 0) return;
            if (kind === 'show') fx.move([{internal_id: 'b', tx_gen: 5, target_rect: bInner}]);
            else fx.root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'b', tx_gen: 5}]});
        };
        fx.move([
            {internal_id: 'a', tx_gen: 5, target_rect: T_RED},
            {internal_id: 'b', tx_gen: 5, target_rect: bOuter},
        ]);
        assert.deepEqual(a.writes, [P_RED, T_RED], kind);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 5, observed_rect: T_RED,
        }], kind);
        if (kind === 'show') {
            assert.deepEqual(b.writes, [bInner], kind);
            assert.deepEqual(fx.applied('b'), [{
                type: 'FrameApplied', internal_id: 'b', tx_gen: 5, observed_rect: bInner,
            }], kind);
        } else {
            assert.deepEqual(b.writes, [], kind);
            assert.equal(b.minimized, true, kind);
            assert.deepEqual(fx.applied('b'), [], kind);
        }
    }
});

for (const boundary of ['refused', 'restore', 'sibling']) {
    test(`KWin same-generation hide survives RestoreAll at ${boundary}`, () => {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        const target = boundary === 'sibling' ? fx.managed('b', T_RED) : a;
        target.skipPager = false;
        fx.hide(...(target === a ? ['a'] : ['a', 'b']));
        fx.resetTrace(a, target);
        const replay = value => {
            if (value) return;
            fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
            fx.hide(target.internalId);
        };
        if (boundary === 'refused') {
            a.refuse = true;
            a.onSkipTaskbar = replay;
        } else {
            a.onMinimized = replay;
        }
        fx.root.executeCommand({type: 'RestoreAll', token: 77});
        assert.deepEqual(fx.events.filter(e => e.type === 'WindowHidden').map(e => e.internal_id), [target.internalId]);
        assert.deepEqual([target.minimized, target.skipTaskbar, target.skipSwitcher, target.skipPager],
            [true, true, true, true]);
        assert.equal(fx.events.at(-1).failed, 1);
        a.refuse = false;
        a.onMinimized = a.onSkipTaskbar = null;
        assert.equal(fx.root.restoreAllHiddenSync(), 1);
        assert.deepEqual([target.minimized, target.skipTaskbar, target.skipSwitcher, target.skipPager],
            [false, false, false, false]);
    });
}

test('KWin rejected nested move cannot interrupt fullscreen flag restoration', () => {
    const fx = stagingFixture();
    const a = fx.managed('a', F_RED);
    a.fullScreen = true;
    a.skipPager = false;
    fx.hide('a');
    a.onSkipTaskbar = () => fx.move([{internal_id: 'a', tx_gen: 2, target_rect: T_RED}]);
    fx.show('a');
    assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false, false]);
    assert.deepEqual(a.writes, []);
    assert.deepEqual(fx.applied('a').map(e => e.tx_gen), [2]);
    assert.equal(fx.root.restoreAllHiddenSync(), 0);
});

test('KWin authority fences (focusFence, snapshotFloor, teardown, newer show/hide) stop attempts and remaining siblings at every mutation boundary', () => {
    const boundaries = ['restore', 'skipTaskbar', 'skipSwitcher', 'skipPager', 'desktops', 'tile', 'setMaximize', 'P', 'T'];
    const fenceFaults = ['disableReenable', 'disable', 'restoreAll', 'fullRefresh', 'floor', 'teardown'];

    for (const fault of fenceFaults) {
        for (const boundary of boundaries) {
            const fx = stagingFixture();
            const a = fx.managed('a', F_RED);
            const b = fx.managed('b', {x: 20, y: 20, width: 300, height: 300});
            const bTarget = {x: 40, y: 40, width: 320, height: 320};
            if (boundary === 'restore' || boundary.startsWith('skip')) {
                a.skipPager = false;
                fx.hide('a');
            }
            fx.resetTrace(a, b);
            let fired = false, afterInterrupt;
            const inject = () => {
                if (fired) return;
                fired = true;
                if (fault === 'disableReenable') {
                    fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: false});
                    fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: true});
                } else if (fault === 'disable') {
                    fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: false});
                } else if (fault === 'restoreAll') {
                    fx.root.executeCommand({type: 'RestoreAll', token: 77});
                } else if (fault === 'fullRefresh') {
                    fx.root.executeCommand({type: 'RequestFullRefresh'});
                } else if (fault === 'floor') {
                    fx.root.snapshotFloor++;
                } else if (fault === 'teardown') {
                    fx.root.lifetime.live = false;
                }
                afterInterrupt = a.trace.slice();
            };
            if (boundary === 'restore') a.onMinimized = value => { if (!value) inject(); };
            else if (boundary === 'skipTaskbar') a.onSkipTaskbar = () => inject();
            else if (boundary === 'skipSwitcher') a.onSkipSwitcher = () => inject();
            else if (boundary === 'skipPager') a.onSkipPager = inject;
            else if (boundary === 'desktops') a.onDesktops = inject;
            else if (boundary === 'tile') a.onTile = inject;
            else if (boundary === 'setMaximize') a.onMaximize = inject;
            else if (boundary === 'P') a.afterFrameWrite = (_r, i) => { if (i === 0) inject(); };
            else if (boundary === 'T') a.afterFrameWrite = (_r, i) => { if (i === 1) inject(); };

            fx.move([
                {internal_id: 'a', tx_gen: 5, target_rect: T_RED},
                {internal_id: 'b', tx_gen: 5, target_rect: bTarget},
            ]);
            const tag = `${fault}@${boundary}`;
            assert.deepEqual(fx.applied('a'), [], tag);
            assert.deepEqual(b.writes, [], `${tag} touched sibling`);
            assert.deepEqual(fx.applied('b'), [], `${tag} confirmed sibling`);
            // A nested RestoreAll must finish the saved flags itself. Nothing
            // in the interrupted attempt may write after that call returns.
            assert.deepEqual(a.trace, afterInterrupt, tag);
            if (fault === 'restoreAll' && boundary.startsWith('skip')) {
                assert.deepEqual([a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false], tag);
            } else if (boundary === 'restore') {
                if (fault !== 'restoreAll') {
                    assert.equal(a.trace.some(s => s.startsWith('skip')), false, tag);
                }
                assert.deepEqual(a.writes, [], tag);
            } else if (boundary === 'skipTaskbar') {
                assert.equal(a.trace.some(s => s.startsWith('skipSwitcher') || s.startsWith('skipPager')), false, tag);
                assert.deepEqual(a.writes, [], tag);
            } else if (boundary === 'skipSwitcher') {
                assert.equal(a.trace.some(s => s.startsWith('skipPager')), false, tag);
                assert.deepEqual(a.writes, [], tag);
            } else if (boundary === 'desktops' || boundary === 'tile' || boundary === 'setMaximize') {
                assert.deepEqual(a.writes, [], tag);
            } else if (boundary === 'P') {
                assert.deepEqual(a.writes, [P_RED], tag);
                if (fault !== 'teardown') {
                    a.frameGeometryChanged.emit();
                    assert.deepEqual(fx.observed('a').at(-1), {
                        type: 'WindowGeometryObserved', internal_id: 'a', tx_gen: 5, rect: P_RED, left_mouse_down: false,
                    }, `${tag} leaked P marker`);
                }
            }
        }
    }

    // Newer show / newer hide across all boundaries stops outer without overwriting newer state or emitting stale receipt.
    for (const kind of ['newerShow', 'newerHide']) {
        for (const boundary of boundaries) {
            const fx = stagingFixture();
            const a = fx.managed('a', F_RED);
            const newerTarget = {x: 1300, y: 20, width: 500, height: 300};
            if (boundary === 'restore' || boundary.startsWith('skip')) {
                a.skipPager = false;
                fx.hide('a');
            }
            fx.resetTrace(a);
            let fired = false;
            const inject = () => {
                if (fired) return;
                fired = true;
                if (kind === 'newerShow') fx.move([{internal_id: 'a', tx_gen: 6, target_rect: newerTarget}]);
                else fx.root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 6}]});
            };
            if (boundary === 'restore') a.onMinimized = value => { if (!value) inject(); };
            else if (boundary === 'skipTaskbar') a.onSkipTaskbar = () => inject();
            else if (boundary === 'skipSwitcher') a.onSkipSwitcher = () => inject();
            else if (boundary === 'skipPager') a.onSkipPager = inject;
            else if (boundary === 'desktops') a.onDesktops = inject;
            else if (boundary === 'tile') a.onTile = inject;
            else if (boundary === 'setMaximize') a.onMaximize = inject;
            else if (boundary === 'P') a.afterFrameWrite = (_r, i) => { if (i === 0) inject(); };
            else if (boundary === 'T') a.afterFrameWrite = (_r, i) => { if (i === 1) inject(); };

            fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
            const tag = `${kind}@${boundary}`;
            if (kind === 'newerShow') {
                assert.deepEqual(a.frameGeometry, newerTarget, tag);
                assert.deepEqual(fx.applied('a'), [{
                    type: 'FrameApplied', internal_id: 'a', tx_gen: 6, observed_rect: newerTarget,
                    ...(boundary === 'restore' || boundary.startsWith('skip') ? {restored_hide: 1} : {}),
                }], tag);
            } else {
                assert.equal(a.minimized, true, tag);
                assert.deepEqual(fx.applied('a'), [], tag);
            }
        }
    }

    // Inactive management before ShowAndMove starts prevents frame writes and receipts.
    {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        fx.root.executeCommand({type: 'UpdateRuntimeConfig', wm_active: false});
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.deepEqual(a.writes, []);
        assert.deepEqual(fx.applied('a'), []);
    }
});

test('KWin permission loss, fullscreen, manipulation, user minimize, sibling replacement and live topology replacement stop staged continuation', () => {
    // Pre-frame and mid-move guards: permission loss, fullscreen, manipulation, deletion.
    for (const [fault, when] of [
        ['moveable', 'setMaximize'], ['moveable', 'P'],
        ['resizeable', 'setMaximize'], ['resizeable', 'P'],
        ['fullScreen', 'before'], ['fullScreen', 'setMaximize'], ['fullScreen', 'P'],
        ['move', 'before'], ['move', 'setMaximize'], ['move', 'P'],
        ['resize', 'before'], ['resize', 'setMaximize'], ['resize', 'P'],
        ['deleted', 'setMaximize'], ['deleted', 'P'], ['deleted', 'T'],
    ]) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        const applyFault = () => {
            if (fault === 'moveable' || fault === 'resizeable') a[fault] = false;
            else a[fault] = true;
        };
        if (when === 'before') applyFault();
        else if (when === 'setMaximize') a.onMaximize = applyFault;
        else if (when === 'P') a.afterFrameWrite = (_r, i) => { if (i === 0) applyFault(); };
        else if (when === 'T') a.afterFrameWrite = (_r, i) => { if (i === 1) applyFault(); };

        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        const tag = `${fault}@${when}`;
        assert.deepEqual(a.writes, when === 'P' ? [P_RED] : when === 'T' ? [P_RED, T_RED] : [], tag);
        assert.deepEqual(fx.applied('a'), [], tag);
        if (when === 'P' && fault !== 'deleted') {
            a.frameGeometryChanged.emit();
            assert.equal(fx.observed('a').at(-1).tx_gen, 5, `${tag} leaked P marker`);
        }
    }

    // Publish the user edge even if its notification is delayed until after recovery.
    for (const delay of [false, true]) {
        for (const when of ['restore', 'skipTaskbar', 'skipSwitcher', 'skipPager', 'setMaximize', 'P', 'T']) {
            const fx = stagingFixture();
            const a = fx.managed('a', F_RED);
            a.skipPager = false;
            fx.hide('a');
            fx.resetTrace(a);
            const triggerMinimize = () => {
                a.delay = delay;
                a.minimized = true;
            };
            if (when === 'restore') a.onMinimized = value => { if (!value) triggerMinimize(); };
            else if (when.startsWith('skip')) a[`onS${when.slice(1)}`] = triggerMinimize;
            else if (when === 'setMaximize') a.onMaximize = triggerMinimize;
            else if (when === 'P') a.afterFrameWrite = (_r, i) => { if (i === 0) triggerMinimize(); };
            else a.afterFrameWrite = (_r, i) => { if (i === 1) triggerMinimize(); };
            fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
            const tag = `minimize(delay=${delay})@${when}`;
            assert.deepEqual(a.writes, when === 'T' ? [P_RED, T_RED] : when === 'P' ? [P_RED] : [], tag);
            assert.deepEqual(fx.applied('a'), [], tag);
            assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [true, false, false, false], tag);
            assert.equal(fx.root.restoreAllHiddenSync(), 0, tag);
            assert.equal(a.minimized, true, tag);
            a.minimizedChanged.emit();
            assert.deepEqual(
                fx.events.filter(e => e.type === 'WindowStateChanged').map(e => e.is_minimized),
                [true],
                tag
            );
        }
    }

    // Only the original owned restore may clear its hide (both newer and same-generation replacement hides).
    for (const [showGen, hideGen] of [[3, 4], [2, 2]]) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.skipPager = false;
        fx.root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: 2}]});
        fx.resetTrace(a);
        let replaced = false;
        a.onMinimized = value => {
            if (value || replaced) return;
            replaced = true;
            fx.move([{internal_id: 'a', tx_gen: showGen, is_native_fullscreen: true}]);
            fx.root.executeCommand({type: 'HideAndFocus', hides: [{internal_id: 'a', tx_gen: hideGen}]});
        };
        fx.move([{internal_id: 'a', tx_gen: 2, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [], `${showGen}/${hideGen}`);
        assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [true, true, true, true], `${showGen}/${hideGen}`);
        assert.equal(fx.root.restoreAllHiddenSync(), 1, `${showGen}/${hideGen}`);
        assert.deepEqual([a.minimized, a.skipTaskbar, a.skipSwitcher, a.skipPager], [false, false, false, false], `${showGen}/${hideGen}`);
    }

    // Sibling replacement during a's setMaximize/P/T never touches replacement b; self-replacement during P/T stops a.
    for (const when of ['setMaximize', 'P', 'T']) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        fx.managed('b', {x: 20, y: 20, width: 300, height: 300});
        let replacementB;
        const replaceB = () => {
            fx.root.disconnectWindow('b');
            delete fx.root.trackedWindows.b;
            replacementB = fx.managed('b', {x: 50, y: 50, width: 200, height: 200});
        };
        if (when === 'setMaximize') a.onMaximize = replaceB;
        else if (when === 'P') a.afterFrameWrite = (_r, i) => { if (i === 0) replaceB(); };
        else a.afterFrameWrite = (_r, i) => { if (i === 1) replaceB(); };
        fx.move([
            {internal_id: 'a', tx_gen: 5, target_rect: T_RED},
            {internal_id: 'b', tx_gen: 5, target_rect: {x: 100, y: 100, width: 400, height: 400}},
        ]);
        assert.deepEqual(a.writes, [P_RED, T_RED], when);
        assert.deepEqual(fx.applied('a'), [{
            type: 'FrameApplied', internal_id: 'a', tx_gen: 5, observed_rect: T_RED,
        }], when);
        assert.deepEqual(replacementB.writes, [], when);
        assert.deepEqual(fx.applied('b'), [], when);
    }
    for (const when of ['P', 'T']) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        let replacementA;
        a.afterFrameWrite = (_r, i) => {
            if ((when === 'P' && i === 0) || (when === 'T' && i === 1)) {
                fx.root.disconnectWindow('a');
                delete fx.root.trackedWindows.a;
                replacementA = fx.managed('a', {x: 50, y: 50, width: 200, height: 200});
            }
        };
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.deepEqual(a.writes, when === 'P' ? [P_RED] : [P_RED, T_RED], when);
        assert.deepEqual(replacementA.writes, [], when);
        assert.deepEqual(fx.applied('a'), [], when);
    }

    // Live output identity recheck before final staged write T: topology replacement or removal during P aborts T.
    for (const mode of ['replaceDestination', 'replaceSource', 'removeDestination']) {
        const fx = stagingFixture();
        const a = fx.managed('a', F_RED);
        a.afterFrameWrite = (_r, i) => {
            if (i !== 0) return;
            if (mode === 'replaceDestination') {
                fx.workspace.screens = [fx.primary, {...fx.secondary, geometry: {...fx.secondary.geometry}}];
            } else if (mode === 'replaceSource') {
                fx.workspace.screens = [{...fx.primary, geometry: {...fx.primary.geometry}}, fx.secondary];
            } else {
                fx.workspace.screens = [fx.primary];
            }
        };
        fx.move([{internal_id: 'a', tx_gen: 5, target_rect: T_RED}]);
        assert.deepEqual(a.writes, [P_RED], mode);
        assert.deepEqual(fx.applied('a'), [], mode);
        a.frameGeometryChanged.emit();
        assert.deepEqual(fx.observed('a').at(-1), {
            type: 'WindowGeometryObserved', internal_id: 'a', tx_gen: 5, rect: P_RED, left_mouse_down: false,
        }, `${mode} leaked P marker`);
    }
});

// Run the actual popup callbacks. Model only the compositor focus and visibility edges.
function popupFixture() {
    const workspace = {activeWindow: {internalId: 'app'}};
    const Qt = {ShiftModifier: 0x02000000, AltModifier: 0x08000000, Key_Escape: 0x01000000,
        callLater(fn) { fn(); }};
    const events = [];
    const root = {lifetime: {live: true}, connected: true, pendingModalToken: 0,
        modalOverlayEnabled: true, modalOverlayTitle: '__aerogrid_modal_overlay__'};
    const timer = {restart() { this.running = true; }, stop() { this.running = false; }};
    const overlay = {visible: false, active: false, raise() {}, requestActivate() {}};
    const input = {activeFocus: false};
    const context = {root, KWin: {Workspace: workspace}, Qt, modalKeys: input,
        modalOverlay: overlay, modalFocusTimer: timer};
    for (const [, name, body] of qml.matchAll(/^    function (\w+)(\([^\n]*\) \{[\s\S]*?^    \})/gm)) {
        root[name] = runInNewContext(`(function ${body})`, context);
    }
    root.queueEvent = event => events.push(structuredClone(event));
    const block = qml.split('id: modalOverlay\n')[1].split('\n    }')[0];
    const pressed = runInNewContext('(' + block.split('Keys.onPressed: ')[1].split('\n            }')[0] + '\n})', context);
    const press = (key, modifiers = 0, isAutoRepeat = false) => pressed({key, modifiers, isAutoRepeat});
    const bindings = [70, 82, Qt.Key_Escape, 72, 74, 75, 76].map((qt_key, id) =>
        ({qt_key, id: id + 1, shift: id >= 3, alt: id >= 3}));
    const open = (token = 1, keys = bindings) => root.executeCommand({type: 'EnterModalOverlay', token, bindings: keys});
    function focus() {
        overlay.active = true;
        root.ackModalOverlayFocus();
        input.activeFocus = true;
        root.ackModalOverlayFocus();
    }
    const timeout = runInNewContext('(() => {' + qml.split('id: modalFocusTimer')[1]
        .split('onTriggered: {')[1].split('\n        }')[0] + '\n})', context);
    return {root, workspace, events, overlay, input, timer, press, open, focus, timeout, block, Qt};
}

test('KWin popup grab gates service keys on actual input focus, including shifted chords', () => {
    const {events, press, open, focus, block, Qt} = popupFixture();
    open();
    press(70);
    assert.deepEqual(events, []);
    assert.match(block, /flags: Qt\.Popup /);
    focus();
    press(70);
    press(70, 0, true);
    press(82);
    press(Qt.Key_Escape);
    for (const key of [72, 74, 75, 76]) {
        press(key);
        press(key, Qt.ShiftModifier | Qt.AltModifier);
    }
    assert.deepEqual(events, [{type: 'ModalAck', token: 1, ok: true},
        ...[1, 2, 3, 4, 5, 6, 7].map(binding_id => ({type: 'HotkeyTriggered', binding_id}))]);
});

test('KWin popup reports a single failure before focus, a single exit after focus or replay loss', () => {
    for (const [token, focused] of [[1, false], [1, true], [0, false], [0, true]]) {
        const {root, open, focus, events, overlay, timer, timeout} = popupFixture();
        open(token);
        assert.equal(timer.running, true);
        if (focused) focus();
        if (focused) {
            overlay.visible = false;
            root.dismissModalOverlay();
        } else timeout();
        root.dismissModalOverlay();
        assert.equal(overlay.visible, false);
        assert.equal(timer.running, false);
        if (token && !focused) {
            assert.equal(events.length, 1);
            assert.equal(events[0].type, 'ModalAck');
            assert.equal(events[0].ok, false);
        } else {
            assert.deepEqual(events, [...(token ? [{type: 'ModalAck', token, ok: true}] : []),
                {type: 'TrayAction', action: 'ExitModeToMain'}]);
        }
    }
});

test('KWin popup handles unbound Escape and synchronous hide without a second exit', () => {
    for (const escape of [false, true]) {
        const {root, open, focus, events, overlay, press, Qt} = popupFixture();
        open(2, []);
        focus();
        let visible = true;
        Object.defineProperty(overlay, 'visible', {get() { return visible; }, set(value) {
            visible = value;
            assert.equal(value, false);
            root.dismissModalOverlay();
        }});
        if (escape) press(Qt.Key_Escape);
        else root.executeCommand({type: 'ExitModalOverlay'});
        assert.deepEqual(events, [{type: 'ModalAck', token: 2, ok: true},
            ...(escape ? [{type: 'TrayAction', action: 'ExitModeToMain'}] : [])]);
    }
});

test('KWin popup stays unmanaged even when untitled and without internalWindow', () => {
    const {root} = popupFixture();
    assert.equal(root.isInternalOverlay({resourceClass: 'kwin_wayland', popupWindow: true, caption: ''}), true);
    assert.equal(root.isInternalOverlay({resourceClass: 'editor', caption: root.modalOverlayTitle}), false);
    assert.equal(root.isInternalOverlay({resourceClass: 'editor', caption: ''}), false);
});

test('a rejected popup acknowledgement or exit requests a snapshot to restore main', () => {
    for (const event of [{type: 'ModalAck', token: 9, ok: true},
        {type: 'TrayAction', action: 'ExitModeToMain'}, {type: 'HotkeyTriggered', binding_id: 2}]) {
        const {root, pollCall} = fixture();
        root.pendingEvents = [event];
        root.flushEvents();
        root.onFinished([false]);
        root.startPoll();
        assert.deepEqual(JSON.parse(pollCall.arguments[0]).windows, []);
    }
});

test('KWin trackWindow emits WindowFocused after WindowCreated only for live active managed windows', () => {
    function trackFixture() {
        const events = [];
        let monitorRestarts = 0;
        const workspace = {desktops: ['d0'], activeWindow: null};
        const root = {
            trackedWindows: {}, windowSignals: {}, hiddenSavedFlags: {},
            lifetime: {live: true}, pendingEvents: events, snapshotFloor: 0, latestFocusGen: 0,
            focusFence: 0, wmActive: true, modalOverlayTitle: '__aerogrid_modal_overlay__',
        };
        for (const [, name, body] of qml.matchAll(/^    function (\w+)(\([^\n]*\) \{[\s\S]*?^    \})/gm)) {
            root[name] = runInNewContext(`(function ${body})`, {
                root,
                KWin: {Workspace: workspace},
                Qt: {callLater() {}, rect: (x, y, width, height) => ({x, y, width, height}),
                    point: (x, y) => ({x, y})},
                roundRect: r => root.roundRect(r),
                modalOverlay: {visible: false},
                modalFocusTimer: {stop() {}},
                monitorDebounceTimer: {restart() { monitorRestarts++; }},
                eventBatchTimer: {start() {}},
            });
        }
        function makeWin(internalId, extra = {}) {
            const win = {
                internalId,
                caption: `Win-${internalId}`,
                resourceClass: 'test-app',
                pid: 1234,
                deleted: false,
                minimized: false,
                fullScreen: false,
                normalWindow: true,
                moveable: true,
                resizeable: true,
                skipPager: false,
                skipSwitcher: false,
                skipTaskbar: false,
                frameGeometry: {x: 10, y: 20, width: 400, height: 300},
                ...extra,
            };
            for (const signal of ['frameGeometryChanged', 'captionChanged', 'fullScreenChanged',
                'minimizedChanged', 'interactiveMoveResizeStarted', 'interactiveMoveResizeFinished']) {
                win[signal] = {connect(fn) { this.emit = fn; }, disconnect() { delete this.emit; }};
            }
            return win;
        }
        return {root, workspace, events, makeWin, monitorRestarts: () => monitorRestarts};
    }

    // 1. emitCreated = true with workspace.activeWindow === win queues [WindowCreated, WindowFocused].
    {
        const {root, workspace, events, makeWin} = trackFixture();
        const win = makeWin('active-new');
        workspace.activeWindow = win;
        root.trackWindow(win, true);
        assert.deepEqual(events.map(e => e.type), ['WindowCreated', 'WindowFocused']);
        assert.equal(events[0].window.internal_id, 'active-new');
        assert.equal(events[1].internal_id, 'active-new');
    }

    // 2. emitCreated = true with workspace.activeWindow !== win queues [WindowCreated] only.
    {
        const {root, workspace, events, makeWin} = trackFixture();
        const other = makeWin('other');
        const win = makeWin('inactive-new');
        workspace.activeWindow = other;
        root.trackWindow(win, true);
        assert.deepEqual(events.map(e => e.type), ['WindowCreated']);
        assert.equal(events[0].window.internal_id, 'inactive-new');
    }

    // 3. emitCreated = false (startup enumeration) with activeWindow === win queues neither.
    {
        const {root, workspace, events, makeWin} = trackFixture();
        const win = makeWin('startup-active');
        workspace.activeWindow = win;
        root.trackWindow(win, false);
        assert.deepEqual(events, []);
    }

    // 4. Internal overlay and dock windows never emit WindowFocused even if activeWindow === win.
    {
        const {root, workspace, events, makeWin, monitorRestarts} = trackFixture();
        const internal = makeWin('internal-1', {internalWindow: true});
        workspace.activeWindow = internal;
        root.trackWindow(internal, true);
        assert.deepEqual(events, []);

        const overlay = makeWin('overlay-1', {resourceClass: 'kwin_wayland', popupWindow: true, caption: ''});
        workspace.activeWindow = overlay;
        root.trackWindow(overlay, true);
        assert.deepEqual(events, []);

        const dock = makeWin('dock-1', {dock: true});
        workspace.activeWindow = dock;
        root.trackWindow(dock, true);
        assert.deepEqual(events, []);
        assert.equal(monitorRestarts(), 1);
    }

    // 5. Defensive !win.deleted guard suppresses WindowFocused if window vanishes mid-track.
    {
        const {root, workspace, events, makeWin} = trackFixture();
        const win = makeWin('vanished-new');
        workspace.activeWindow = win;
        const origSnapshot = root.snapshotWindow;
        root.snapshotWindow = w => {
            const snap = origSnapshot(w);
            w.deleted = true;
            return snap;
        };
        root.trackWindow(win, true);
        assert.deepEqual(events.map(e => e.type), ['WindowCreated']);
    }
});
