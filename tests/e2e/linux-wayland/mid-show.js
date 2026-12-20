// Appended only to the disposable installed copy. Lose dispatch, not the
// socket reader: EOF and recovery must run through the real bridge.
{
    const proto = AeroGridGnomeBridge.prototype;
    const dispatch = proto._handleDaemonMessage;
    let hide, stream, show;
    proto._handleDaemonMessage = function (msg) {
        if (show)
            return;
        if (msg.type === 'ShowAndMove' && hide) {
            const op = msg.ops.find(o => o.window_id === hide.window_id && o.unhide);
            if (op && this._connection === stream && this._hiddenByAerospace.has(op.window_id)) {
                show = op.tx_gen;
                return;
            }
        }
        dispatch.call(this, msg);
        if (msg.type === 'HideAndFocus' && msg.hides.length === 1) {
            [hide] = msg.hides;
            stream = this._connection;
            global.aeroGridMidShow = () => ({
                id: hide.window_id, hide: hide.tx_gen, show: show ?? null,
                connected: this._connection === stream,
                disconnected: !this._connection && !this._destroyed,
                armed: Boolean(this._disconnectRestoreTimer),
                armedUs: this._armedUs ?? null,
                firedUs: this._firedUs ?? null,
                // Older bridges return a count; #166 reports unresolved owners too.
                timerRestored: typeof this._timerResult === 'number'
                    ? this._timerResult : this._timerResult?.restored ?? null,
                timerFailed: typeof this._timerResult === 'number'
                    ? 0 : this._timerResult?.failed ?? null,
                owned: [...this._hiddenByAerospace],
            });
        }
    };
}
