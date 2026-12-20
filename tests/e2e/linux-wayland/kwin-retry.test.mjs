import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {test} from 'node:test';
import {runInNewContext} from 'node:vm';

// Exercise the production QML JavaScript with the D-Bus call boundary captured.
const qml = readFileSync(new URL('../../../bridges/kwin-plasma6/contents/ui/main.qml', import.meta.url), 'utf8');
const push = qml.split('id: pushCall')[1].split('\n    }')[0];
const poll = qml.split('id: pollCall')[1].split('\n    }')[0];

function fixture() {
    const sent = [];
    const root = {
        connected: true, bridgeId: 'one', daemonEpoch: 7, batchSerial: 0,
        pushFailCount: 0, inFlightBatch: '', pendingEvents: [{type: 'FullSnapshot'}],
        trackedWindows: {}, lifetime: {live: true}, snapshotMonitors: () => [],
    };
    const pushCall = {call() { sent.push(this.arguments[0]); }};
    const pollCall = {call() {}};
    const eventBatchTimer = {start() { this.running = true; }};
    const context = {root, pushCall, pollCall, eventBatchTimer, Qt: {callLater: fn => fn()},
        reconnectTimer: {start() { this.running = true; }},
        disconnectRestoreTimer: {start() { this.running = true; }, stop() { this.running = false; }},
        modalFocusTimer: {stop() {}}, modalOverlay: {visible: true}};
    for (const name of ['flushEvents', 'startPoll', 'closeModalOverlay', 'handlePollEnvelope', 'executeCommand', 'queueEvent', 'affectsGrab', 'pollFailed']) {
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
