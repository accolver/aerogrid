// Injected into _send only in a private headless Shell. Exercise the real
// snapshot and transport, dropping both state deltas and refreshing once
// with both workspace hides still owned by this same bridge instance.
if (msg.type === 'WindowHidden' && this._visibleBeforeHide) {
    this._lateHidden.push(msg);
    return;
}
if (msg.type === 'WindowStateChanged' && msg.is_minimized !== undefined) {
    console.log(`AG-DROP-MINIMIZE:${msg.window_id}:${msg.is_minimized}`);
    msg = this._snapshot(false);
} else if (msg.type === 'WindowHidden' && this._hiddenByAerospace.size === 2) {
    if (this._hiddenRefreshGen === undefined) {
        this._hiddenRefreshGen = msg.tx_gen;
        this._send(this._snapshot(false));
    } else if (msg.tx_gen > this._hiddenRefreshGen) {
        // Wait for a new layout from Brain, not merely a queued Hello.
        console.log('AG-REFRESH-HIDDEN');
    }
}
