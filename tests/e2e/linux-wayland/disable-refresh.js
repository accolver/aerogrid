// Injected after each command in the disposable Shell's read loop.
if (msg.type === 'UpdateRuntimeConfig') {
    if (this._wmActive && this._disableRefreshSent) {
        this._secondDisable = true;
    } else if (!this._wmActive && this._hiddenByAerospace.size === 2) {
        if (!this._disableRefreshSent) {
            // #108: a same-stream refresh while disable is in progress.
            this._disableRefreshSent = true;
            this._send(this._snapshot(false));
            console.log('AG-DISABLE-REFRESH');
        } else if (this._secondDisable && !this._cutAt) {
            // #118: lose the queued show, including any already buffered bytes.
            this._cutAt = GLib.get_monotonic_time();
            this._cutConn = conn;
            this._handleDisconnect(conn);
            return;
        } else if (this._visibleBeforeHide && this._lateHidden.length === 2) {
            // #117: deliver the old visible sample before the real hide replies.
            const sample = this._visibleBeforeHide;
            this._visibleBeforeHide = null;
            this._send(sample);
            for (const ack of this._lateHidden) this._send(ack);
            if (sample.windows.every(w => !w.is_minimized)) console.log('AG-VISIBLE-BEFORE-HIDDEN');
        } else if (this._cutAt && conn !== this._cutConn) {
            console.log(`AG-INACTIVE-REPLAY:${GLib.get_monotonic_time() - this._cutAt}`);
        }
    }
}
