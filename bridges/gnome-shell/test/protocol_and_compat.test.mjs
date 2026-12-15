import test from 'node:test';
import assert from 'node:assert/strict';

import {
    BoundedNdjsonReader,
    MAX_LINE_BYTES,
    encodeNdjsonLine,
} from '../protocol.js';
import {
    extractGnomeMonitors,
    extractGnomeWindowSnapshot,
    getDefaultSeat,
    getMaximizeFlags,
    normalizeModalKeyval,
    safeUnmaximize,
} from '../compat.js';

test('BoundedNdjsonReader handles chunked UTF-8 frames and CRLF', () => {
    const reader = new BoundedNdjsonReader(1024);
    const enc = new TextEncoder();
    const part1 = enc.encode('{"type":"Hello","n":1}\r\n{"type":"Pi');
    const part2 = enc.encode('ng","msg":"ok — ✓"}\n');

    const r1 = reader.pushChunk(part1);
    assert.equal(r1.ok, true);
    assert.deepEqual(r1.messages, [{ type: 'Hello', n: 1 }]);

    const r2 = reader.pushChunk(part2);
    assert.equal(r2.ok, true);
    assert.deepEqual(r2.messages, [{ type: 'Ping', msg: 'ok — ✓' }]);
});

test('BoundedNdjsonReader strictly rejects oversized frames before OOM (R1-C3)', () => {
    const reader = new BoundedNdjsonReader(64);
    const oversized = new Uint8Array(65).fill(0x61); // 'a' * 65 without newline
    const res = reader.pushChunk(oversized);
    assert.equal(res.ok, false);
    assert.match(res.error, /64 byte limit/);

    // Reader resets cleanly and accepts subsequent valid frames
    const next = reader.pushChunk(encodeNdjsonLine({ type: 'Ok' }, 64));
    assert.equal(next.ok, true);
    assert.deepEqual(next.messages, [{ type: 'Ok' }]);
});

test('BoundedNdjsonReader rejects invalid UTF-8 and non-object JSON', () => {
    const reader = new BoundedNdjsonReader(1024);
    const badUtf8 = new Uint8Array([0xff, 0xfe, 0x0a]);
    assert.equal(reader.pushChunk(badUtf8).ok, false);

    const arrFrame = new TextEncoder().encode('[1,2,3]\n');
    assert.equal(reader.pushChunk(arrFrame).ok, false);
    assert.equal(MAX_LINE_BYTES, 1024 * 1024);
});

test('safeUnmaximize handles GNOME 46-48, GNOME 49-51 partial tile, and null actor guard (R1-C4)', () => {
    // GNOME 49-51 with null compositor private MUST NOT call unmaximize (prevents Mutter SIGSEGV!)
    let called = false;
    const unrealized = {
        get_compositor_private: () => null,
        get_maximize_flags: () => 3,
        set_unmaximize_flags: () => {
            called = true;
        },
    };
    assert.equal(safeUnmaximize(unrealized), false);
    assert.equal(called, false);

    // GNOME 49-51 partial vertical edge-tile (flag = 2) uses `set_unmaximize_flags(2)`
    let seenFlags = 0;
    const gnome50 = {
        get_compositor_private: () => ({}),
        get_maximize_flags: () => 2,
        set_unmaximize_flags: (f) => {
            seenFlags = f;
        },
    };
    assert.equal(getMaximizeFlags(gnome50), 2);
    assert.equal(safeUnmaximize(gnome50), true);
    assert.equal(seenFlags, 2);

    // GNOME 46-48 exposes axis properties and requires unmaximize(flags).
    let legacyFlags = 0;
    const gnome46 = {
        get_compositor_private: () => ({}),
        get_maximized: () => { throw new Error('legacy getter should not be called'); },
        maximized_horizontally: true,
        maximized_vertically: false,
        unmaximize: (f) => {
            legacyFlags = f;
        },
    };
    assert.equal(getMaximizeFlags(gnome46), 1);
    assert.equal(safeUnmaximize(gnome46), true);
    assert.equal(legacyFlags, 1);
    gnome46.maximized_vertically = true;
    assert.equal(getMaximizeFlags(gnome46), 3);
});

test('getDefaultSeat prefers GNOME 51 stage.context.get_backend() over legacy Clutter backend', () => {
    const seat51 = { id: 'gnome51-seat' };
    const legacySeat = { id: 'legacy-seat' };
    const global51 = {
        stage: { context: { get_backend: () => ({ get_default_seat: () => seat51 }) } },
    };
    const clutter = {
        get_default_backend: () => ({ get_default_seat: () => legacySeat }),
    };
    assert.equal(getDefaultSeat(global51, clutter), seat51);
    assert.equal(getDefaultSeat({}, clutter), legacySeat);
});

test('BoundedNdjsonReader handles multi-byte UTF-8 split mid-character across chunks (R1-L5)', () => {
    const reader = new BoundedNdjsonReader(1024);
    const full = new TextEncoder().encode('{"type":"Title","t":"✓🚀"}\n');
    // Push 1 byte at a time so every multi-byte UTF-8 codepoint splits across chunk boundaries!
    const all = [];
    for (let i = 0; i < full.length; i++) {
        const res = reader.pushChunk(full.slice(i, i + 1));
        assert.equal(res.ok, true);
        all.push(...res.messages);
    }
    assert.deepEqual(all, [{ type: 'Title', t: '✓🚀' }]);
});

test('safeUnmaximize calls 0-arg unmaximize() on GNOME 49+ builds without get_maximized (R1-H6)', () => {
    let arity = -1;
    const gnome49ZeroArg = {
        get_compositor_private: () => ({}),
        maximized_horizontally: true,
        maximized_vertically: true,
        unmaximize(...args) {
            arity = args.length;
        },
    };
    assert.equal(safeUnmaximize(gnome49ZeroArg), true);
    assert.equal(arity, 0);
});

test('normalizeModalKeyval handles Shift+letter, CapsLock, and shifted ASCII punctuation (R1-C7)', () => {
    assert.equal(normalizeModalKeyval(0x0048, true), 0x0068); // 'H' -> 'h'
    assert.equal(normalizeModalKeyval(0x0048, false), 0x0068); // CapsLock 'H' -> 'h'
    assert.equal(normalizeModalKeyval(0x0021, true), 0x0031); // '!' -> '1'
    assert.equal(normalizeModalKeyval(0x003a, true), 0x003b); // ':' -> ';'
    assert.equal(normalizeModalKeyval(0x0031, false), 0x0031); // '1' unchanged
});

test('extractGnomeMonitors resolves connector names and extractGnomeWindowSnapshot maps types (R1-M5, R1-L5)', () => {
    const globalObj = {
        workspace_manager: {
            get_workspace_by_index: () => ({
                get_work_area_for_monitor: (i) => ({ x: i * 1920, y: 32, width: 1920, height: 1048 }),
            }),
        },
        stage: {
            context: {
                get_backend: () => ({
                    get_monitor_manager: () => ({
                        get_display_name: (i) => (i === 1 ? 'DP-1' : null),
                    }),
                }),
            },
        },
    };
    const layoutManager = {
        primaryIndex: 0,
        monitors: [
            { x: 0, y: 0, width: 1920, height: 1080, connector: 'eDP-1', geometry_scale: 2 },
            { x: 1920, y: 0, width: 2560, height: 1440, geometry_scale: 1 },
            { x: 4480, y: 0, width: 1920, height: 1080, geometry_scale: 1 },
        ],
    };
    const mons = extractGnomeMonitors(globalObj, layoutManager);
    assert.equal(mons[0].name, 'eDP-1');
    assert.equal(mons[1].name, 'DP-1');
    assert.equal(mons[2].name, 'monitor-2');

    const snap = extractGnomeWindowSnapshot(
        {
            get_id: () => 42,
            get_pid: () => 999,
            get_wm_class: () => 'Firefox',
            get_wm_class_instance: () => 'Navigator',
            get_title: () => 'Picture-in-Picture',
            get_window_type: () => 11, // tooltip
            get_role: () => 'PictureInPicture',
            is_above: () => true,
            get_frame_rect: () => ({ x: 10, y: 20, width: 480, height: 270 }),
        },
        {}
    );
    assert.equal(snap.window_type, 'tooltip');
    assert.equal(snap.wm_role, 'PictureInPicture');
    assert.equal(snap.is_above, true);
});
