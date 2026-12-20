// Test-only GNOME extension: independent observations, no AeroGrid protocol access.
import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {VirtualInput} from './virtual-input.js';

let chordEnableCount = 0;

function rect(r) {
    return [r.x, r.y, r.width, r.height];
}

function hasSingleFlagPair(argv, flag, value) {
    let matches = 0;
    let count = 0;
    for (let i = 0; i < argv.length; i++) {
        if (argv[i] === flag) {
            count++;
            if (i + 1 < argv.length && argv[i + 1] === value)
                matches++;
        }
    }
    return count === 1 && matches === 1;
}

function checkPrivateDir(path, selfUid) {
    const info = Gio.File.new_for_path(path).query_info(
        'standard::type,standard::is-symlink,unix::mode,unix::uid',
        Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS,
        null
    );
    return !info.get_is_symlink() &&
        info.get_file_type() === Gio.FileType.DIRECTORY &&
        info.get_attribute_uint32('unix::uid') === selfUid &&
        (info.get_attribute_uint32('unix::mode') & 0o777) === 0o700;
}

class ChordInput {
    constructor() {
        const dir = GLib.get_user_runtime_dir();
        if (GLib.getenv('AEROGRID_GNOME_LOADED_CHORDS') !== '1' ||
            GLib.getenv('AEROGRID_BUDGETS') !== 'loaded' ||
            GLib.getenv('AEROGRID_GNOME_TRACE') !== '0' ||
            GLib.getenv('AEROGRID_GNOME_WAL_TIMINGS') !== '0' ||
            GLib.getenv('AEROGRID_X11_WAL_TIMINGS') !== '0' ||
            GLib.getenv('GSETTINGS_BACKEND') !== 'keyfile' ||
            !/^\/tmp\/aerogrid-test\.[A-Za-z0-9]{8}\/run$/.test(dir))
            throw new Error('Chord input requires the private GNOME loaded runner');

        for (const forbidden of [
            'AEROGRID_MODAL', 'AEROGRID_GESTURES', 'AEROGRID_MIXED',
            'AEROGRID_MINIMIZE_REFRESH', 'AEROGRID_KWIN_EXISTING',
            'AEROGRID_GNOME_WAL_COLLISION', 'AEROGRID_EXPERIMENTAL_MINIMIZE',
            'AEROGRID_EXPERIMENTAL_RESIZE_PARK',
        ]) {
            const val = GLib.getenv(forbidden);
            if (val !== null && val !== '' && val !== '0')
                throw new Error(`Forbidden override ${forbidden} for chord input`);
        }
        if (typeof GLib.listenv === 'function') {
            for (const key of GLib.listenv()) {
                if (key.startsWith('AEROGRID_EXPERIMENTAL_')) {
                    const val = GLib.getenv(key);
                    if (val !== null && val !== '' && val !== '0')
                        throw new Error(`Forbidden experimental override ${key}`);
                }
            }
        }

        const root = dir.slice(0, -4);
        const sessionBus = GLib.getenv('DBUS_SESSION_BUS_ADDRESS');
        const headlessPid = GLib.getenv('AEROGRID_HEADLESS_PID');
        if (GLib.getenv('HOME') !== `${root}/home` ||
            GLib.getenv('XDG_DATA_HOME') !== `${root}/data` ||
            GLib.getenv('XDG_CONFIG_HOME') !== `${root}/config` ||
            GLib.getenv('XDG_CACHE_HOME') !== `${root}/cache` ||
            GLib.getenv('XDG_STATE_HOME') !== `${root}/state` ||
            !sessionBus ||
            GLib.getenv('DBUS_SYSTEM_BUS_ADDRESS') !== sessionBus ||
            GLib.getenv('DISPLAY') ||
            GLib.getenv('WAYLAND_SOCKET') ||
            ![null, '', 'aerogrid-test'].includes(GLib.getenv('WAYLAND_DISPLAY')) ||
            ![null, '', 'gtk'].includes(GLib.getenv('AEROGRID_TOOLKIT')) ||
            !headlessPid || !/^[1-9][0-9]*$/.test(headlessPid) ||
            GLib.file_read_link('/proc/self') !== headlessPid)
            throw new Error('Chord input requires an isolated private session');

        const [, bytes] = GLib.file_get_contents('/proc/self/cmdline');
        const argv = new TextDecoder().decode(bytes).split('\0');
        if (!argv.includes('--wayland') || !argv.includes('--headless') ||
            !argv.includes('--no-x11') ||
            !hasSingleFlagPair(argv, '--virtual-monitor', '8016x800') ||
            !hasSingleFlagPair(argv, '--wayland-display', 'aerogrid-test'))
            throw new Error('Chord input requires headless 8016x800 no-X11 GNOME Shell');

        const tmpInfo = Gio.File.new_for_path('/tmp').query_info(
            'standard::is-symlink',
            Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS,
            null
        );
        const selfUid = Gio.File.new_for_path('/proc/self').query_info(
            'unix::uid',
            Gio.FileQueryInfoFlags.NONE,
            null
        ).get_attribute_uint32('unix::uid');
        if (tmpInfo.get_is_symlink() || !checkPrivateDir(root, selfUid) || !checkPrivateDir(dir, selfUid))
            throw new Error('Chord input requires canonical owner-only 0700 disposable root');

        const genPath = GLib.build_filenamev([dir, 'observer-generation']);
        let existing = 0;
        if (GLib.file_test(genPath, GLib.FileTest.EXISTS)) {
            try {
                const [, raw] = GLib.file_get_contents(genPath);
                const parsed = Number(new TextDecoder().decode(raw).trim());
                existing = Number.isInteger(parsed) && parsed > 0 ? parsed : 1;
            } catch {
                existing = 1;
            }
        }
        const generation = Math.max(existing, chordEnableCount) + 1;
        chordEnableCount = generation;
        GLib.file_set_contents(genPath, `${generation}\n`);
        if (generation !== 1)
            throw new Error(`Observer already enabled in private session (generation ${generation})`);

        const backend = global.stage.context?.get_backend?.() ?? Clutter.get_default_backend();
        this.keyboard = backend.get_default_seat().create_virtual_device(
            Clutter.InputDeviceType.KEYBOARD_DEVICE
        );
        this.generation = generation;
        this.requestPath = GLib.build_filenamev([dir, 'chord.json']);
        this.lastSerial = 0;
        this.lastReceipt = null;
        this.pinnedActions = null;
        this.lastRawNow = 0;
        this.lastTimestamp = 0;
        this.error = null;
        this.inFlight = false;
    }

    _shellState() {
        const overview = Boolean(Main.overview.visible);
        const normal = Main.actionMode === Shell.ActionMode.NORMAL;
        const modalCount = Number(Main.modalCount ?? 0);
        const grabbed = Boolean(global.stage.is_grabbed);
        const hasGrabActor = global.stage.get_grab_actor() !== null;
        const noneAction = Meta.KeyBindingAction.NONE;
        const actions = {
            // Mutter expects XKB keycodes (evdev KEY_2=3 + 8, KEY_1=2 + 8).
            '2': global.display.get_keybinding_action(3 + 8, Clutter.ModifierType.MOD1_MASK),
            '1': global.display.get_keybinding_action(2 + 8, Clutter.ModifierType.MOD1_MASK),
        };
        return {
            ready: !overview && normal && modalCount === 0 && !grabbed && !hasGrabActor,
            overview,
            normal,
            modal_count: modalCount,
            grabbed,
            has_grab_actor: hasGrabActor,
            none_action: noneAction,
            actions,
        };
    }

    sample() {
        return {
            observer_gen: this.generation,
            ...this._shellState(),
            serial: this.lastSerial,
            receipt: this.lastReceipt,
            error: this.error,
        };
    }

    _nextTimestamp() {
        const now = GLib.get_monotonic_time();
        if (!Number.isSafeInteger(now) || now <= 0)
            throw new Error('invalid_timestamp');
        if (now < this.lastRawNow)
            throw new Error('clock_regressed');
        this.lastRawNow = now;
        const ts = now > this.lastTimestamp ? now : this.lastTimestamp + 1;
        this.lastTimestamp = ts;
        return ts;
    }

    processPending() {
        if (!GLib.file_test(this.requestPath, GLib.FileTest.EXISTS))
            return;
        let rawBytes;
        try {
            [, rawBytes] = GLib.file_get_contents(this.requestPath);
        } catch {
            if (this.error === null)
                this.error = 'read_failed';
            return;
        } finally {
            try {
                GLib.unlink(this.requestPath);
            } catch {
                // Already removed.
            }
        }
        if (this.error !== null)
            return;
        if (this.inFlight) {
            this.error = 'reentrant_request';
            return;
        }
        this.inFlight = true;
        try {
            let req;
            try {
                req = JSON.parse(new TextDecoder().decode(rawBytes));
            } catch {
                this.error = 'bad_request';
                return;
            }
            if (!req || typeof req !== 'object' || Array.isArray(req)) {
                this.error = 'bad_request';
                return;
            }
            if (!Number.isInteger(req.serial) || req.serial !== this.lastSerial + 1) {
                this.error = 'bad_serial';
                return;
            }
            if (req.target !== '2' && req.target !== '1') {
                this.error = 'bad_target';
                return;
            }
            const expected = req.expected_actions;
            if (!expected || typeof expected !== 'object' ||
                !Number.isInteger(expected['2']) || !Number.isInteger(expected['1']) ||
                expected['2'] === Meta.KeyBindingAction.NONE ||
                expected['1'] === Meta.KeyBindingAction.NONE ||
                expected['2'] === expected['1']) {
                this.error = 'bad_expected_actions';
                return;
            }

            const state = this._shellState();
            if (!state.ready) {
                this.error = 'shell_not_ready';
                return;
            }
            const a2 = state.actions['2'];
            const a1 = state.actions['1'];
            if (a2 === state.none_action || a1 === state.none_action || a2 === a1 ||
                a2 !== expected['2'] || a1 !== expected['1'] ||
                (this.pinnedActions !== null &&
                    (a2 !== this.pinnedActions['2'] || a1 !== this.pinnedActions['1']))) {
                this.error = 'action_mismatch';
                return;
            }
            if (this.pinnedActions === null)
                this.pinnedActions = {'2': a2, '1': a1};

            // Fixed evdev chords only: Left Alt (56) + KEY_2 (3) or KEY_1 (2).
            const keys = req.target === '2' ? [56, 3] : [56, 2];
            const held = [];
            let pressErr = null;
            let releaseErr = null;
            let pressTs = null;
            let releaseTs = null;
            try {
                for (const key of keys) {
                    const ts = this._nextTimestamp();
                    if (pressTs === null)
                        pressTs = ts;
                    this.keyboard.notify_key(ts, key, Clutter.KeyState.PRESSED);
                    held.push(key);
                }
            } catch (err) {
                pressErr = err;
            } finally {
                for (const key of held.reverse()) {
                    try {
                        let ts;
                        try {
                            ts = this._nextTimestamp();
                        } catch (err) {
                            if (!releaseErr)
                                releaseErr = err;
                            ts = ++this.lastTimestamp;
                        }
                        this.keyboard.notify_key(ts, key, Clutter.KeyState.RELEASED);
                        releaseTs = ts;
                    } catch (err) {
                        if (!releaseErr)
                            releaseErr = err;
                    }
                }
            }
            if (pressErr || releaseErr) {
                if (pressErr?.message === 'clock_regressed' || releaseErr?.message === 'clock_regressed')
                    this.error = 'clock_regressed';
                else if (pressErr && releaseErr)
                    this.error = 'press_and_release_failed';
                else if (releaseErr)
                    this.error = 'release_failed';
                else
                    this.error = 'press_failed';
                return;
            }
            this.lastSerial = req.serial;
            this.lastReceipt = {
                serial: req.serial,
                target: req.target,
                press_us: pressTs,
                release_us: releaseTs,
            };
        } finally {
            this.inFlight = false;
        }
    }

    close() {
        this.keyboard = null;
    }
}

export default class Observer extends Extension {
    enable() {
        let seq = 0;
        const changes = GLib.getenv('AEROGRID_MID_SHOW') === '1' ? new Map() : null;
        const replacement = GLib.getenv('AEROGRID_GNOME_REPLACE') === '1';
        this.changes = changes;
        if (GLib.getenv('AEROGRID_GESTURES') === '1')
            this.input = new VirtualInput();
        else if (GLib.getenv('AEROGRID_GNOME_LOADED_CHORDS') === '1')
            this.chords = new ChordInput();
        this.chordsStartupDone = false;
        const path = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'frames.json']);
        this.timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            if (this.chords) {
                // Only dismiss overview at startup; mid-run overview/modal/grab must surface as not-ready.
                if (!this.chordsStartupDone) {
                    if (Main.layoutManager._startingUp)
                        return GLib.SOURCE_CONTINUE;
                    if (Main.overview.visible)
                        Main.overview.hide();
                    if (Main.overview.visible || Main.actionMode !== Shell.ActionMode.NORMAL ||
                        Number(Main.modalCount ?? 0) !== 0 || global.stage.is_grabbed ||
                        global.stage.get_grab_actor() !== null)
                        return GLib.SOURCE_CONTINUE;
                    this.chordsStartupDone = true;
                }
            } else {
                // The first gesture frame enables the bridge. Hiding the overview
                // during startup can strand Shell's reactive cover above the tiles.
                const starting = this.input && seq === 0;
                if (starting && Main.layoutManager._startingUp)
                    return GLib.SOURCE_CONTINUE;
                if (Main.overview.visible)
                    Main.overview.hide();
                if (starting && (Main.overview.visible || Main.actionMode !== Shell.ActionMode.NORMAL))
                    return GLib.SOURCE_CONTINUE;
            }
            if (GLib.getenv('AEROGRID_GNOME_TRAY_QUIT') === '1') {
                const request = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'tray-quit']);
                if (GLib.file_test(request, GLib.FileTest.EXISTS)) {
                    const items = Main.panel.statusArea['aerospace-rs']?.menu._getMenuItems() ?? [];
                    const quit = items.find(item => item.label?.text === 'Quit AeroGrid');
                    if (quit) {
                        GLib.unlink(request);
                        quit.activate(null);
                    }
                }
            }
            const ws = global.workspace_manager.get_workspace_by_index(0);
            if (GLib.getenv('AEROGRID_MINIMIZE_REFRESH') === '1') {
                for (const action of ['minimize', 'unminimize']) {
                    const request = GLib.build_filenamev([GLib.get_user_runtime_dir(), action]);
                    if (GLib.file_test(request, GLib.FileTest.EXISTS)) {
                        const [, bytes] = GLib.file_get_contents(request);
                        const id = Number(new TextDecoder().decode(bytes));
                        GLib.unlink(request);
                        const win = global.get_window_actors().map(a => a.meta_window)
                            .find(w => w?.get_id() === id && w.get_title()?.startsWith('AeroGridFixture-'));
                        win[action]();
                    }
                }
            }
            const fixtures = global.get_window_actors().map(actor => actor.meta_window)
                .filter(w => w?.get_title()?.startsWith('AeroGridFixture-'));
            if (changes) {
                for (const w of fixtures) {
                    if (changes.has(w))
                        continue;
                    changes.set(w, 0);
                    const signals = ['position-changed', 'size-changed', 'notify::minimized'];
                    if (replacement)
                        signals.push('notify::fullscreen', 'notify::maximized-horizontally',
                            'notify::maximized-vertically', 'notify::skip-taskbar', 'notify::above');
                    for (const signal of signals)
                        w.connectObject(signal, () => changes.set(w, changes.get(w) + 1), this);
                }
            }
            const windows = fixtures.map(w => ({
                changes: changes?.get(w),
                flags: replacement ? [w.is_fullscreen(), w.maximized_horizontally,
                    w.maximized_vertically, w.is_skip_taskbar(), w.is_above()] : undefined,
                pid: w.get_pid(),
                id: w.get_id(),
                title: w.get_title(),
                frame: rect(w.get_frame_rect()),
                minimized: w.minimized,
                focused: global.display.focus_window === w,
            }));
            const area = rect(ws.get_work_area_for_monitor(Main.layoutManager.primaryIndex));
            const outputs = Main.layoutManager.monitors.map(rect);
            const primary = Main.layoutManager.primaryIndex + 1;
            const areas = outputs.map((_, i) => rect(ws.get_work_area_for_monitor(i)));
            if (GLib.getenv('AEROGRID_GNOME_WAL_COLLISION') === '1') {
                let collision = null;
                let timeout = null;
                const items = Main.panel.statusArea['aerospace-rs']?.menu._getMenuItems() ?? [];
                for (const item of items) {
                    const match = item.label?.text?.match(
                        /^WAL Warning: WAL commit failed \(plan=\d+, wal_seq=(\d+)\): .*\(os error 17\)/);
                    if (match)
                        collision = Number(match[1]);
                    const late = item.label?.text?.match(
                        /^WAL Warning: WAL commit failed \(plan=\d+, wal_seq=(\d+)\): WAL commit exceeded bounded timeout/);
                    if (late)
                        timeout = Number(late[1]);
                }
                // Publish only the failed WAL sequence, paired with the next frame.
                const warning = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'wal-warning.json']);
                GLib.file_set_contents(warning, JSON.stringify({
                    collision,
                    timeout,
                    seq: seq + 1,
                }));
            }
            GLib.file_set_contents(path, JSON.stringify({
                midShow: global.aeroGridMidShow?.(),
                seq: ++seq, area, windows, outputs, primary, areas,
                input: this.input?.sample(),
                chords: this.chords?.sample(),
            }));
            // Process at most one pending chord request strictly after frame publication
            // so its receipt appears only after release in a subsequent observer tick.
            this.chords?.processPending();
            // Optional diagnostic flush after independent frame publication.
            return GLib.SOURCE_CONTINUE;
        });
    }

    disable() {
        if (this.timer)
            GLib.Source.remove(this.timer);
        this.timer = 0;
        for (const w of this.changes?.keys() ?? [])
            w.disconnectObject(this);
        this.changes = null;
        this.input?.close();
        this.input = null;
        this.chords?.close();
        this.chords = null;
    }
}
