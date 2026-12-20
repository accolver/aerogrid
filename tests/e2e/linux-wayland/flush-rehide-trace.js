// Injected into the private observer timer, independent of the assertion data.
// Skip unchanged samples. Never interrupt independent native frame publication.
try {
    const trace = global.aeroGridRehide;
    const locked = Main.sessionMode.isLocked === true;
    if (trace && (trace.order !== this.lastOrder || trace.errors !== this.lastErrors || locked !== this.lastLock)) {
        const body = JSON.stringify({...trace, observerSeq: seq,
            flushedUs: GLib.get_monotonic_time(), locked});
        // Only ASCII enum labels, booleans, null and bounded numbers.
        if (body.length <= 65536) {
            const file = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'rehide-live.json']);
            GLib.file_set_contents(file, body);
            this.lastOrder = trace.order;
            this.lastErrors = trace.errors;
            this.lastLock = locked;
        }
    }
} catch {
    // A failed flush may leave a stale trace; its last sequence/time is explicit.
}
