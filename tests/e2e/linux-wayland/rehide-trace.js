// Appended only to the disposable installed GNOME extension. Shell's global
// outlives a disable/enable cycle. Never retain windows, messages or strings
// from the client. The observer samples this ring independently of the bridge.
{
    const trace = global.aeroGridRehide ??= {
        events: [], dropped: 0, errors: 0, streams: 0, order: 0,
    };
    const sockets = new WeakMap();
    const number = value => Number.isSafeInteger(value) && value >= 0 ? value : null;

    function record(bridge, kind, op = {}, extra = {}) {
        const conn = bridge._connection;
        if (conn && !sockets.has(conn))
            sockets.set(conn, ++trace.streams);
        const id = number(op.window_id);
        const win = bridge._trackedWindows?.get(id)?.win;
        const event = {
            kind, us: GLib.get_monotonic_time(), stream: sockets.get(conn) ?? 0,
            locked: Main.sessionMode.isLocked === true,
            depth: number(bridge._writeQueue?.length), refresh: bridge._refreshPending === true,
            ...extra,
        };
        if (id !== null) {
            event.id = id;
            event.minimized = win ? Boolean(win.minimized) : null;
            event.owned = bridge._hiddenByAerospace?.has(id) === true;
            event.pending = number(bridge._pendingMinimizeOps?.get(id) ?? 0);
        }
        if (op.tx_gen !== undefined)
            event.tx = number(op.tx_gen);
        if (op.unhide !== undefined)
            event.unhide = op.unhide === true;
        event.order = ++trace.order;
        if (trace.events.length === 96) {
            trace.events.shift();
            trace.dropped++;
        }
        trace.events.push(event);
        if (kind === 'hello' && event.reconnect)
            trace.reconnect = event;
        if (kind === 'disable')
            trace.disable = event;
        if (kind === 'close')
            trace.close = event;
        if (kind === 'warning')
            trace.warning = event;
    }

    function inspect(bridge, method, args, suffix) {
        try {
            const msg = args[0];
            if (method === '_handleDaemonMessage') {
                if (msg.type === 'ShowAndMove' || msg.type === 'HideAndFocus') {
                    const show = msg.type === 'ShowAndMove';
                    for (const op of (show ? msg.ops : msg.hides))
                        record(bridge, (show ? 'show' : 'hide') + suffix, op);
                    if (msg.focus)
                        record(bridge, 'focus' + suffix, msg.focus, {focus: number(msg.focus.focus_gen)});
                } else if (!suffix && msg.type === 'UpdateTrayState' && msg.state?.wal_warning) {
                    const text = msg.state.wal_warning;
                    const match = /^WAL commit failed \(plan=\d+, wal_seq=(\d+)\): (.*)/.exec(text);
                    const reason = match?.[2] ?? '';
                    const warning = reason.startsWith('WAL commit exceeded bounded timeout')
                        ? 'timeout' : reason.includes('(os error 17)') ? 'collision' : 'other';
                    record(bridge, 'warning', {}, {warning, wal: number(Number(match?.[1]))});
                } else if (!suffix && msg.type === 'UpdateRuntimeConfig') {
                    record(bridge, 'runtime', {}, {active: msg.wm_active === true});
                } else if (!suffix && msg.type === 'RestoreAll') {
                    record(bridge, 'restore');
                }
            } else if (method === '_send') {
                if (msg.type === 'Hello')
                    record(bridge, 'hello', {}, {reconnect: msg.is_reconnect === true});
                if (msg.type === 'WindowHidden' || msg.type === 'FrameApplied')
                    record(bridge, msg.type === 'WindowHidden' ? 'hidden-attempt' : 'frame-attempt', msg);
                if (msg.type === 'WindowFocused')
                    record(bridge, 'focus-notify', msg);
                if (msg.type === 'FocusApplied')
                    record(bridge, 'focus-attempt', msg, {focus: number(msg.focus_gen)});
                if (msg.type === 'ExternalActivateWindowRequested')
                    record(bridge, 'activation-attempt', msg);
            } else if (method === '_onWindowMinimizedChanged') {
                record(bridge, 'notify', {window_id: args[1]});
            } else if (method === '_closeSocket') {
                if (bridge._connection)
                    record(bridge, 'close');
            } else {
                record(bridge, 'disable' + suffix, {}, {count: number(bridge._hiddenByAerospace?.size)});
            }
        } catch {
            trace.errors++;
        }
    }

    const proto = AeroGridGnomeBridge.prototype;
    for (const name of ['_handleDaemonMessage', '_send', '_onWindowMinimizedChanged', '_closeSocket', 'disable']) {
        const original = proto[name];
        proto[name] = function (...args) {
            inspect(this, name, args, '');
            if (name !== '_handleDaemonMessage' && name !== 'disable')
                return original.apply(this, args);
            let suffix = '-error';
            try {
                const result = original.apply(this, args);
                suffix = '-result';
                return result;
            } finally {
                inspect(this, name, args, suffix);
            }
        };
    }
}
