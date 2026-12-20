// Appended only to the disposable installed GNOME extension. Shell's global
// outlives a disable/enable cycle. Never retain windows, messages or strings
// from the client. The observer samples this ring independently of the bridge.
{
    const trace = global.aeroGridRehide ??= {
        events: [], dropped: 0, errors: 0, streams: 0, order: 0,
    };
    const sockets = new WeakMap();
    const number = value => Number.isSafeInteger(value) && value >= 0 ? value : null;
    // A geometry burst must never displace the re-hide or WAL evidence.
    const adoption = GLib.getenv?.('AEROGRID_TOOLKIT') === 'qt'
        ? (global.aeroGridAdoption ??= {events: [], order: 0, dropped: 0, errors: 0, flushErrors: 0})
        : null;

    const frames = {show: 'target_rect', 'frame-attempt': 'observed_rect', geometry: 'rect', created: 'frame'};
    function recordAdoption(event, op) {
        try {
            const {kind, us, stream, id, tx, focus} = event;
            const row = {kind, us, stream, id, tx, focus};
            if (frames[kind]) {
                const r = op[frames[kind]];
                row.kind = kind === 'show' ? 'target' : kind === 'frame-attempt' ? 'readback' : kind;
                row.rect = [r.x, r.y, r.width, r.height];
                if (!row.rect.every(Number.isSafeInteger) || id === undefined ||
                    (['show', 'frame-attempt'].includes(kind) && !Number.isSafeInteger(tx)))
                    throw new Error('invalid frame');
            } else if (kind === 'focus' || kind === 'focus-attempt') {
                if (!Number.isSafeInteger(focus))
                    throw new Error('invalid focus generation');
            } else if (kind !== 'focus-notify' && kind !== 'destroyed') {
                return;
            }
            if (number(us) === null || number(stream) === null ||
                (id === undefined && (kind === 'destroyed' || op.window_id !== null)))
                throw new Error('invalid event');
            row.order = ++adoption.order;
            if (adoption.events.length === 64) {
                adoption.events.shift();
                adoption.dropped++;
            }
            adoption.events.push(row);
        } catch {
            adoption.errors++;
        }
    }

    function record(bridge, kind, op = {}, extra = {}) {
        const conn = bridge._connection;
        if (conn && !sockets.has(conn))
            sockets.set(conn, ++trace.streams);
        const id = number(op.window_id);
        const event = {
            kind, us: GLib.get_monotonic_time(), stream: sockets.get(conn) ?? 0,
            ...extra,
        };
        if (id !== null)
            event.id = id;
        if (op.tx_gen !== undefined)
            event.tx = number(op.tx_gen);
        // Freeze payload evidence before any potentially reentrant Mutter read.
        if (adoption)
            recordAdoption(event, op);
        if (['geometry', 'created', 'destroyed'].includes(kind))
            return;
        event.locked = Main.sessionMode.isLocked === true;
        event.depth = number(bridge._writeQueue?.length);
        event.refresh = bridge._refreshPending === true;
        if (id !== null) {
            const win = bridge._trackedWindows?.get(id)?.win;
            event.minimized = win ? Boolean(win.minimized) : null;
            event.owned = bridge._hiddenByAerospace?.has(id) === true;
            event.pending = number(bridge._pendingMinimizeOps?.get(id) ?? 0);
        }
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
                if (adoption && msg.type === 'WindowCreated')
                    record(bridge, 'created', msg.window);
                if (adoption && msg.type === 'WindowDestroyed')
                    record(bridge, 'destroyed', msg);
                if (adoption && msg.type === 'WindowGeometryObserved')
                    record(bridge, 'geometry', msg);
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
