// Disposable bridge only. Keep the socket reader and all other replies live.
{
    const proto = AeroGridGnomeBridge.prototype;
    const {enable, disable, _send: send, _handleDaemonMessage: dispatch} = proto;
    const streams = new WeakMap();
    const state = global.aeroReplacement = {
        streams: 0, hides: 0, withheld: 0, restores: 0, arms: 0, fires: 0,
        enables: 0, hellos: 0, stateChanges: 0, show: null,
    };
    let owner, stream, op, retired;
    proto.enable = function () {
        state.enables++;
        enable.call(this);
        // Shell can reuse the extension object. Compare actual ownership sets.
        if (state.disabled)
            state.fresh = retired !== this._hiddenByAerospace && !this._hiddenByAerospace.size;
    };
    proto.disable = function () {
        retired = this._hiddenByAerospace;
        const win = this._trackedWindows.get(state.id)?.win;
        const parked = this === owner && this._connection === stream &&
            win?.minimized && this._hiddenByAerospace.has(state.id);
        disable.call(this);
        state.disabled = parked && !win.minimized && !this._hiddenByAerospace.size &&
            !this._disconnectRestoreTimer && !this._connection && this._destroyed &&
            state.restores === 1;
    };
    proto._handleDaemonMessage = function (msg) {
        if (msg.type === 'ShowAndMove' && msg.ops.some(o => o.window_id === state.id))
            state.show = true;
        if (msg.type === 'HideAndFocus' && msg.hides.length) {
            state.hides += msg.hides.length;
            [op] = msg.hides;
            owner = this;
            stream = this._connection;
            state.id ??= op.window_id;
            state.hide = op.tx_gen;
            state.stream = streams.get(stream);
        }
        return dispatch.call(this, msg);
    };
    proto._send = function (msg) {
        if (state.disabled && msg.type === 'Hello')
            state.hellos++;
        if (state.disabled && msg.type === 'WindowStateChanged' && msg.window_id === state.id)
            state.stateChanges++;
        if (msg.type === 'Hello' && this._connection && !streams.has(this._connection)) {
            streams.set(this._connection, ++state.streams);
            if (state.disabled) {
                const target = msg.windows.find(w => w.window_id === state.id);
                state.visibleHello = msg.is_reconnect && target?.is_minimized === false &&
                    target.hidden_by_aerospace === false;
            }
        }
        if (msg.type === 'WindowHidden' && this === owner && this._connection === stream &&
            msg.window_id === state.id && msg.window_id === op.window_id &&
            msg.tx_gen === op.tx_gen && this._trackedWindows.get(state.id)?.win.minimized &&
            this._hiddenByAerospace.has(state.id)) {
            if (state.disabled && state.visibleHello && state.stream > state.firstStream &&
                msg.tx_gen > state.firstHide) {
                state.withheld++;
                return;
            }
            state.firstStream ??= state.stream;
            state.firstHide ??= msg.tx_gen;
        }
        return send.call(this, msg);
    };
    global.aeroGridMidShow = () => owner && ({
        ...state, connected: owner._connection === stream,
        disconnected: !owner._connection && !owner._destroyed,
        owned: [...owner._hiddenByAerospace],
        armed: Boolean(owner._disconnectRestoreTimer),
        armedUs: owner._armedUs ?? null, firedUs: owner._firedUs ?? null,
        timerRestored: owner._timerResult?.restored ?? owner._timerResult ?? null,
        timerFailed: owner._timerResult?.failed ?? 0,
    });
}
