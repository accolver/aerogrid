// Appended only to the disposable installed copy. Withhold dispatch in
// the first scenario only; leave the socket reader and EOF handling live.
{
    const proto = AeroGridGnomeBridge.prototype;
    const dispatch = proto._handleDaemonMessage;
    const prune = GLib.getenv('AEROGRID_GNOME_PRUNE') === '1';
    let hide, stream, show, shownUs, offlineUs, cleanDisconnect;
    if (prune) {
        const send = proto._send;
        proto._send = function (msg) {
            if (show && msg.type === 'FrameApplied' && msg.window_id === hide.window_id &&
                msg.tx_gen === show && this._connection === stream &&
                !this._trackedWindows.get(msg.window_id).win.minimized &&
                !this._hiddenByAerospace.has(msg.window_id))
                shownUs ??= GLib.get_monotonic_time();
            return send.call(this, msg);
        };
        const disconnect = proto._handleDisconnect;
        proto._handleDisconnect = function (conn) {
            const original = stream && this._connection === stream;
            disconnect.call(this, conn);
            if (original && !this._connection) {
                offlineUs = GLib.get_monotonic_time();
                cleanDisconnect = !this._hiddenByAerospace.size && !this._modalActive &&
                    !this._grabbedActions.size && !this._disconnectRestoreTimer;
            }
        };
    }
    proto._handleDaemonMessage = function (msg) {
        if (show && !prune)
            return;
        if (msg.type === 'ShowAndMove' && hide) {
            const op = msg.ops.find(o => o.window_id === hide.window_id && o.unhide);
            if (op && this._connection === stream && this._hiddenByAerospace.has(op.window_id)) {
                show ??= op.tx_gen;
                if (!prune)
                    return;
            }
        }
        dispatch.call(this, msg);
        if (msg.type === 'HideAndFocus' && msg.hides.length === 1) {
            [hide] = msg.hides;
            stream = this._connection;
            global.aeroGridMidShow = () => ({
                shownUs, offlineUs, cleanDisconnect, restores: this._nativeRestores ?? 0,
                nowUs: GLib.get_monotonic_time(),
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
