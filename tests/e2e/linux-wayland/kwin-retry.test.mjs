import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {test} from 'node:test';
import {runInNewContext} from 'node:vm';

// Exercise the production QML JavaScript with the D-Bus call boundary captured.
const qml = readFileSync(new URL('../../../bridges/kwin-plasma6/contents/ui/main.qml', import.meta.url), 'utf8');
const push = qml.split('id: pushCall')[1].split('\n    }')[0];

function fixture() {
    const sent = [];
    const root = {
        connected: true, bridgeId: 'one', daemonEpoch: 7, batchSerial: 0,
        pushFailCount: 0, inFlightBatch: '', pendingEvents: [{type: 'FullSnapshot'}],
        trackedWindows: {}, snapshotMonitors: () => [],
    };
    const pushCall = {call() { sent.push(this.arguments[0]); }};
    const pollCall = {call() {}};
    const eventBatchTimer = {start() { this.running = true; }};
    const context = {root, pushCall, pollCall, eventBatchTimer, Qt: {callLater: fn => fn()},
        modalFocusTimer: {stop() {}}, modalOverlay: {visible: true}};
    for (const name of ['flushEvents', 'startPoll', 'closeModalOverlay', 'handlePollEnvelope']) {
        const source = qml.match(new RegExp(`function ${name}\\([^)]*\\) \\{[\\s\\S]*?\\n    \\}`))[0];
        root[name] = runInNewContext(`(${source})`, context);
    }
    for (const name of ['onFailed', 'onFinished']) {
        const source = push.match(new RegExp(`${name}: ([\\s\\S]*?\\n        \\})`))[1];
        root[name] = runInNewContext(`(${source})`, context);
    }
    return {root, sent, pollCall, eventBatchTimer, context};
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
