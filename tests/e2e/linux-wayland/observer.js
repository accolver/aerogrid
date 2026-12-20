// Test-only GNOME extension: independent observations, no AeroGrid protocol access.
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {VirtualInput} from './virtual-input.js';

function rect(r) {
    return [r.x, r.y, r.width, r.height];
}

export default class Observer extends Extension {
    enable() {
        let seq = 0;
        const changes = GLib.getenv('AEROGRID_MID_SHOW') === '1' ? new Map() : null;
        const replacement = GLib.getenv('AEROGRID_GNOME_REPLACE') === '1';
        this.changes = changes;
        if (GLib.getenv('AEROGRID_GESTURES') === '1')
            this.input = new VirtualInput();
        const path = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'frames.json']);
        this.timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            // The first gesture frame enables the bridge. Hiding the overview
            // during startup can strand Shell's reactive cover above the tiles.
            const starting = this.input && seq === 0;
            if (starting && Main.layoutManager._startingUp)
                return GLib.SOURCE_CONTINUE;
            if (Main.overview.visible)
                Main.overview.hide();
            if (starting && (Main.overview.visible || Main.actionMode !== Shell.ActionMode.NORMAL))
                return GLib.SOURCE_CONTINUE;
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
                seq: ++seq, area, windows, outputs, primary, areas, input: this.input?.sample(),
            }));
            // Optional diagnostic flush after independent frame publication.
            return GLib.SOURCE_CONTINUE;
        });
    }

    disable() {
        GLib.Source.remove(this.timer);
        for (const w of this.changes?.keys() ?? [])
            w.disconnectObject(this);
        this.changes = null;
        this.input?.close();
        this.input = null;
    }
}
