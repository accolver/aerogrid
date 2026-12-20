// Deterministic unit tests for GNOME loaded workspace chord injection in observer.js.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {runInNewContext} from 'node:vm';

const observerSource = readFileSync(new URL('./observer.js', import.meta.url), 'utf8');

function createHarness(overrides = {}) {
    const root = overrides.root ?? '/tmp/aerogrid-test.Ab12Cd34';
    const dir = `${root}/run`;
    const env = {
        AEROGRID_GNOME_LOADED_CHORDS: '1',
        AEROGRID_BUDGETS: 'loaded',
        AEROGRID_GNOME_TRACE: '0',
        AEROGRID_GNOME_WAL_TIMINGS: '0',
        AEROGRID_X11_WAL_TIMINGS: '0',
        GSETTINGS_BACKEND: 'keyfile',
        HOME: `${root}/home`,
        XDG_RUNTIME_DIR: dir,
        XDG_DATA_HOME: `${root}/data`,
        XDG_CONFIG_HOME: `${root}/config`,
        XDG_CACHE_HOME: `${root}/cache`,
        XDG_STATE_HOME: `${root}/state`,
        DBUS_SESSION_BUS_ADDRESS: 'unix:abstract=/tmp/dbus-private',
        DBUS_SYSTEM_BUS_ADDRESS: 'unix:abstract=/tmp/dbus-private',
        AEROGRID_HEADLESS_PID: '4242',
        ...overrides.env,
    };
    const files = new Map(overrides.files ?? []);
    const cmdline = overrides.cmdline ?? [
        'gnome-shell', '--wayland', '--no-x11', '--headless',
        '--virtual-monitor', '8016x800', '--wayland-display', 'aerogrid-test',
    ];
    files.set('/proc/self/cmdline', Buffer.from(`${cmdline.join('\0')}\0`));

    const selfUid = overrides.selfUid ?? 1000;
    const pathMeta = new Map([
        ['/tmp', {symlink: false, dir: true, uid: 0, mode: 0o1777}],
        [root, {symlink: false, dir: true, uid: selfUid, mode: 0o700}],
        [dir, {symlink: false, dir: true, uid: selfUid, mode: 0o700}],
        ['/proc/self', {symlink: false, dir: true, uid: selfUid, mode: 0o555}],
        ...(overrides.pathMeta ?? []),
    ]);

    const actions = new Map([[11, 0], [10, 0], ...(overrides.actions ?? [])]);
    const keyEvents = [];
    let monotonicTime = overrides.startTime ?? 10_000;
    let tick = null;
    let keyboardCreated = 0;
    let overviewHides = 0;
    let grabActor = overrides.grabActor ?? null;
    let isGrabbed = overrides.isGrabbed ?? false;
    const frames = [];

    const Main = {
        actionMode: overrides.actionMode ?? 1,
        modalCount: overrides.modalCount ?? 0,
        layoutManager: {
            _startingUp: overrides.startingUp ?? false,
            primaryIndex: 0,
            monitors: [{x: 0, y: 0, width: 8016, height: 800}],
        },
        overview: {
            visible: overrides.overviewVisible ?? false,
            hide() {
                overviewHides++;
                this.visible = false;
            },
        },
        panel: {statusArea: {}},
    };

    const keyboard = {
        notify_key(ts, key, state) {
            if (overrides.onNotifyKey)
                overrides.onNotifyKey(ts, key, state, keyEvents);
            keyEvents.push({ts, key, state});
        },
    };

    const GLib = {
        PRIORITY_DEFAULT: 0,
        SOURCE_CONTINUE: true,
        FileTest: {EXISTS: 1},
        getenv: k => (Object.hasOwn(env, k) ? env[k] : null),
        listenv: () => Object.keys(env),
        get_user_runtime_dir: () => dir,
        build_filenamev: parts => parts.join('/'),
        file_test: p => files.has(p),
        file_get_contents: p => {
            if (!files.has(p))
                throw new Error(`ENOENT: ${p}`);
            const value = files.get(p);
            return [true, typeof value === 'string' ? Buffer.from(value) : value];
        },
        file_set_contents: (p, text) => {
            files.set(p, text);
            if (p === `${dir}/frames.json`)
                frames.push(JSON.parse(text));
        },
        unlink: p => {
            files.delete(p);
        },
        file_read_link: p => {
            if (p === '/proc/self')
                return overrides.selfPid ?? '4242';
            throw new Error(`readlink ${p}`);
        },
        get_monotonic_time: () => (overrides.getTime ? overrides.getTime() : monotonicTime),
        timeout_add: (_, __, cb) => {
            tick = cb;
            return 99;
        },
        Source: {remove: () => {}},
    };

    const Gio = {
        FileQueryInfoFlags: {NONE: 0, NOFOLLOW_SYMLINKS: 1},
        FileType: {DIRECTORY: 2, REGULAR: 1},
        File: {
            new_for_path: p => ({
                query_info: () => {
                    const meta = pathMeta.get(p);
                    if (!meta)
                        throw new Error(`ENOENT: ${p}`);
                    return {
                        get_is_symlink: () => meta.symlink,
                        get_file_type: () => (meta.dir ? 2 : 1),
                        get_attribute_uint32: attr => (attr === 'unix::uid' ? meta.uid : meta.mode),
                    };
                },
            }),
        },
    };

    const Clutter = {
        InputDeviceType: {KEYBOARD_DEVICE: 1},
        KeyState: {RELEASED: 0, PRESSED: 1},
        ModifierType: {MOD1_MASK: 8},
        get_default_backend: () => {
            throw new Error('must use global.stage.context.get_backend() when available');
        },
    };

    const Meta = {KeyBindingAction: {NONE: 0}};
    const Shell = {ActionMode: {NORMAL: 1, OVERVIEW: 2}};

    const global = {
        workspace_manager: {
            get_workspace_by_index: () => ({
                get_work_area_for_monitor: () => ({x: 0, y: 0, width: 8016, height: 800}),
            }),
        },
        display: {
            focus_window: null,
            get_keybinding_action: (keycode, mods) => {
                assert.equal(mods, Clutter.ModifierType.MOD1_MASK);
                return actions.get(keycode) ?? 0;
            },
        },
        stage: {
            context: {
                get_backend: () => ({
                    get_default_seat: () => ({
                        create_virtual_device: type => {
                            assert.equal(type, Clutter.InputDeviceType.KEYBOARD_DEVICE);
                            keyboardCreated++;
                            return keyboard;
                        },
                    }),
                }),
            },
            get is_grabbed() {
                return isGrabbed;
            },
            get_grab_actor: () => grabActor,
        },
        get_window_actors: () => [],
    };

    const code = `${observerSource.replace(/^import .*;$/gm, '').replace('export default ', '')}\nObserver;`;
    const ObserverClass = runInNewContext(code, {
        Main, GLib, Gio, Clutter, Meta, Shell, global,
        Extension: class {},
        VirtualInput: class {
            sample() {
                return {};
            }
            close() {}
        },
        TextDecoder, TextEncoder,
    });

    return {
        ObserverClass,
        Main,
        GLib,
        files,
        dir,
        actions,
        frames,
        keyEvents,
        get tick() {
            return tick;
        },
        get keyboardCreated() {
            return keyboardCreated;
        },
        get overviewHides() {
            return overviewHides;
        },
        setMonotonicTime(value) {
            monotonicTime = value;
        },
        setGrab(grabbed, actor = null) {
            isGrabbed = grabbed;
            grabActor = actor;
        },
        writeRequest(obj) {
            files.set(`${dir}/chord.json`, JSON.stringify(obj));
        },
    };
}

test('private-session guards fail closed before creating virtual keyboard', () => {
    const cases = [
        {name: 'bad runtime dir', root: '/tmp/not-aerogrid'},
        {name: 'wrong budgets', env: {AEROGRID_BUDGETS: 'loaded-live'}},
        {name: 'trace enabled', env: {AEROGRID_GNOME_TRACE: '1'}},
        {name: 'wal timings enabled', env: {AEROGRID_GNOME_WAL_TIMINGS: '1'}},
        {name: 'x11 wal timings enabled', env: {AEROGRID_X11_WAL_TIMINGS: '1'}},
        {name: 'non-keyfile gsettings', env: {GSETTINGS_BACKEND: 'dconf'}},
        {name: 'leaked DISPLAY', env: {DISPLAY: ':0'}},
        {name: 'foreign Wayland display', env: {WAYLAND_DISPLAY: 'wayland-0'}},
        {name: 'inherited socket', env: {WAYLAND_SOCKET: '3'}},
        {name: 'wrong toolkit', env: {AEROGRID_TOOLKIT: 'qt'}},
        {name: 'unknown experiment', env: {AEROGRID_EXPERIMENTAL_CUSTOM: '1'}},
        {name: 'mismatched HOME', env: {HOME: '/home/user'}},
        {name: 'mismatched system bus', env: {DBUS_SYSTEM_BUS_ADDRESS: 'unix:path=/run/dbus/system_bus_socket'}},
        {name: 'wrong pid', selfPid: '9999'},
        {name: 'missing --no-x11', cmdline: ['gnome-shell', '--wayland', '--headless', '--virtual-monitor', '8016x800', '--wayland-display', 'aerogrid-test']},
        {name: 'mixed virtual monitors', cmdline: ['gnome-shell', '--wayland', '--no-x11', '--headless', '--virtual-monitor', '8016x800', '--virtual-monitor', '2560x1600', '--wayland-display', 'aerogrid-test']},
        {name: 'root group-readable', pathMeta: [['/tmp/aerogrid-test.Ab12Cd34', {symlink: false, dir: true, uid: 1000, mode: 0o750}]]},
        {name: 'root symlink', pathMeta: [['/tmp/aerogrid-test.Ab12Cd34', {symlink: true, dir: true, uid: 1000, mode: 0o700}]]},
        {name: 'modal conflict', env: {AEROGRID_MODAL: '1'}},
        {name: 'experimental override', env: {AEROGRID_EXPERIMENTAL_MINIMIZE: '1'}},
    ];
    for (const tc of cases) {
        const h = createHarness(tc);
        assert.throws(() => new h.ObserverClass().enable(), tc.name);
        assert.equal(h.keyboardCreated, 0, `virtual keyboard created despite ${tc.name}`);
    }
});

test('single observer enable per private session via persistent generation marker', () => {
    const h = createHarness();
    const obs = new h.ObserverClass();
    obs.enable();
    assert.equal(h.keyboardCreated, 1);
    assert.equal(h.files.get(`${h.dir}/observer-generation`).trim(), '1');
    obs.disable();
    assert.throws(() => obs.enable(), /generation/i);
    assert.equal(h.keyboardCreated, 1);
    assert.equal(h.files.get(`${h.dir}/observer-generation`).trim(), '2');

    // Fresh class instance (simulated Shell restart) in same private dir also fails closed.
    const h2 = createHarness({files: [[`${h.dir}/observer-generation`, '1\n']]});
    assert.throws(() => new h2.ObserverClass().enable(), /generation/i);
    assert.equal(h2.keyboardCreated, 0);
});

test('overview dismissed only at startup, never mid-run', () => {
    const h = createHarness({startingUp: true, overviewVisible: true, actionMode: 2});
    new h.ObserverClass().enable();
    h.tick();
    assert.equal(h.overviewHides, 0);
    assert.equal(h.frames.length, 0);
    h.Main.layoutManager._startingUp = false;
    h.tick();
    assert.equal(h.overviewHides, 1);
    assert.equal(h.frames.length, 0); // actionMode still OVERVIEW
    h.Main.actionMode = 1;
    h.tick();
    assert.equal(h.frames.length, 1);
    assert.equal(h.frames[0].chords.ready, true);
    // Mid-run overview appearance MUST NOT be hidden; ready flips false instead.
    h.Main.overview.visible = true;
    h.tick();
    assert.equal(h.overviewHides, 1);
    assert.equal(h.frames[1].chords.overview, true);
    assert.equal(h.frames[1].chords.ready, false);
});

test('injects fixed evdev chords with strictly increasing timestamps and publishes receipt on subsequent tick', () => {
    const h = createHarness({actions: [[11, 71], [10, 72]], startTime: 50_000});
    new h.ObserverClass().enable();
    h.tick();
    assert.equal(h.frames.length, 1);
    assert.deepEqual(h.frames[0].chords.actions, {'2': 71, '1': 72});
    assert.equal(h.frames[0].chords.serial, 0);
    assert.equal(h.frames[0].chords.receipt, null);

    // Queue chord 1 -> target "2" (Alt=56 + KEY_2=3). Monotonic clock stays flat to test strict bumping.
    h.writeRequest({serial: 1, target: '2', expected_actions: {'2': 71, '1': 72}});
    h.tick();
    // Receipt MUST NOT appear in the same tick that ran injection.
    assert.equal(h.frames[1].chords.serial, 0);
    assert.equal(h.frames[1].chords.receipt, null);
    assert.equal(h.keyEvents.length, 4);
    assert.deepEqual(h.keyEvents.map(e => [e.key, e.state]), [
        [56, 1], [3, 1], [3, 0], [56, 0],
    ]);
    for (let i = 1; i < h.keyEvents.length; i++)
        assert.ok(h.keyEvents[i].ts > h.keyEvents[i - 1].ts, 'timestamps must strictly increase');

    // Subsequent tick publishes the receipt.
    h.tick();
    assert.equal(h.frames[2].chords.serial, 1);
    assert.equal(h.frames[2].chords.receipt.serial, 1);
    assert.equal(h.frames[2].chords.receipt.target, '2');
    assert.equal(h.frames[2].chords.receipt.press_us, h.keyEvents[0].ts);
    assert.equal(h.frames[2].chords.receipt.release_us, h.keyEvents[3].ts);
    assert.equal(h.frames[2].chords.error, null);

    // Queue chord 2 -> target "1" (Alt=56 + KEY_1=2).
    h.setMonotonicTime(60_000);
    h.writeRequest({serial: 2, target: '1', expected_actions: {'2': 71, '1': 72}});
    h.tick();
    h.tick();
    assert.equal(h.frames[4].chords.serial, 2);
    assert.equal(h.frames[4].chords.receipt.target, '1');
    assert.deepEqual(h.keyEvents.slice(4).map(e => [e.key, e.state]), [
        [56, 1], [2, 1], [2, 0], [56, 0],
    ]);
});

test('rechecks readiness and actions in Shell at injection and rejects bad serials', () => {
    // Action mismatch at injection -> sticky error, no key events.
    const h1 = createHarness({actions: [[11, 71], [10, 72]]});
    new h1.ObserverClass().enable();
    h1.tick();
    h1.actions.set(11, 99);
    h1.writeRequest({serial: 1, target: '2', expected_actions: {'2': 71, '1': 72}});
    h1.tick();
    h1.tick();
    assert.equal(h1.keyEvents.length, 0);
    assert.equal(h1.frames.at(-1).chords.error, 'action_mismatch');
    assert.equal(h1.frames.at(-1).chords.serial, 0);

    // Shell grab active at injection -> sticky error, no key events.
    const h2 = createHarness({actions: [[11, 71], [10, 72]]});
    new h2.ObserverClass().enable();
    h2.tick();
    h2.setGrab(true, {});
    h2.writeRequest({serial: 1, target: '2', expected_actions: {'2': 71, '1': 72}});
    h2.tick();
    h2.tick();
    assert.equal(h2.keyEvents.length, 0);
    assert.equal(h2.frames.at(-1).chords.error, 'shell_not_ready');

    // Skipped serial -> sticky error, no key events.
    const h3 = createHarness({actions: [[11, 71], [10, 72]]});
    new h3.ObserverClass().enable();
    h3.tick();
    h3.writeRequest({serial: 2, target: '2', expected_actions: {'2': 71, '1': 72}});
    h3.tick();
    h3.tick();
    assert.equal(h3.keyEvents.length, 0);
    assert.equal(h3.frames.at(-1).chords.error, 'bad_serial');
});

test('reverse release in finally and explicit sticky error on failed release', () => {
    // Throw on second press -> releases held Alt in finally, records sticky press_failed.
    const h1 = createHarness({
        actions: [[11, 71], [10, 72]],
        onNotifyKey: (_, key, state) => {
            if (key === 3 && state === 1)
                throw new Error('synthetic press failure');
        },
    });
    new h1.ObserverClass().enable();
    h1.tick();
    h1.writeRequest({serial: 1, target: '2', expected_actions: {'2': 71, '1': 72}});
    h1.tick();
    h1.tick();
    assert.deepEqual(h1.keyEvents.map(e => [e.key, e.state]), [[56, 1], [56, 0]]);
    assert.equal(h1.frames.at(-1).chords.error, 'press_failed');
    assert.equal(h1.frames.at(-1).chords.serial, 0);

    // Throw on releasing key 3 -> STILL releases Alt 56, records sticky release_failed, refuses later requests.
    const h2 = createHarness({
        actions: [[11, 71], [10, 72]],
        onNotifyKey: (_, key, state) => {
            if (key === 3 && state === 0)
                throw new Error('synthetic release failure');
        },
    });
    new h2.ObserverClass().enable();
    h2.tick();
    h2.writeRequest({serial: 1, target: '2', expected_actions: {'2': 71, '1': 72}});
    h2.tick();
    h2.tick();
    assert.deepEqual(h2.keyEvents.map(e => [e.key, e.state]), [[56, 1], [3, 1], [56, 0]]);
    assert.equal(h2.frames.at(-1).chords.error, 'release_failed');
    assert.equal(h2.frames.at(-1).chords.serial, 0);
    // Sticky error blocks subsequent requests.
    h2.writeRequest({serial: 1, target: '2', expected_actions: {'2': 71, '1': 72}});
    h2.tick();
    assert.equal(h2.keyEvents.length, 3);
    assert.equal(h2.frames.at(-1).chords.error, 'release_failed');
});

test('clock regression sets sticky clock_regressed error and non-chord mode omits chords', () => {
    const stamps = [20_000, 19_999, 20_005];
    let idx = 0;
    const h = createHarness({
        actions: [[11, 71], [10, 72]],
        getTime: () => stamps[Math.min(idx++, stamps.length - 1)],
    });
    new h.ObserverClass().enable();
    h.tick();
    h.writeRequest({serial: 1, target: '2', expected_actions: {'2': 71, '1': 72}});
    h.tick();
    h.tick();
    assert.deepEqual(h.keyEvents.map(e => [e.key, e.state]), [[56, 1], [56, 0]]);
    assert.equal(h.frames.at(-1).chords.error, 'clock_regressed');
    assert.equal(h.frames.at(-1).chords.serial, 0);

    // Workload off -> zero virtual keyboard, no chords key serialized in frames.json.
    const off = createHarness({env: {AEROGRID_GNOME_LOADED_CHORDS: '0'}});
    new off.ObserverClass().enable();
    off.tick();
    assert.equal(off.keyboardCreated, 0);
    assert.equal(Object.hasOwn(off.frames[0], 'chords'), false);
});
