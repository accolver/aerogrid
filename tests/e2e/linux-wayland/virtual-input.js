// Disposable observer only. No bridge imports or calls into Meta.Window to start grabs.
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

export class VirtualInput {
    constructor() {
        const dir = GLib.get_user_runtime_dir();
        const [, bytes] = GLib.file_get_contents('/proc/self/cmdline');
        const argv = new TextDecoder().decode(bytes).split('\0');
        if (!/^\/tmp\/aerogrid-test\.\w+\/run$/.test(dir) ||
            GLib.file_read_link('/proc/self') !== GLib.getenv('AEROGRID_HEADLESS_PID') ||
            !argv.includes('--headless') || !argv.includes('--virtual-monitor') ||
            !argv.includes('--no-x11') || !argv.includes('aerogrid-test'))
            throw new Error('Virtual input requires the private headless compositor');

        this.path = GLib.build_filenamev([dir, 'input.json']);
        const seat = (global.stage.context?.get_backend?.() ?? Clutter.get_default_backend()).get_default_seat();
        this.pointer = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this.keyboard = seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        this.serial = 0;
        this.events = [];
        this.signals = ['begin', 'end'].map(phase =>
            global.display.connect(`grab-op-${phase}`, (_, win, op) => {
                if (!win?.get_title()?.startsWith('AeroGridFixture-'))
                    return;
                const {x, y, width, height} = win.get_frame_rect();
                const kind = op === Meta.GrabOp.MOVING || op === Meta.GrabOp.MOVING_UNCONSTRAINED
                    ? 'move' : op === Meta.GrabOp.RESIZING_E ? 'resize' : 'other';
                const alt = Boolean(global.get_pointer()[2] & Clutter.ModifierType.MOD1_MASK);
                this.events.push({phase, kind, id: win.get_id(), alt, frame: [x, y, width, height]});
            }));
    }

    sample() {
        const [x, y, mask] = global.get_pointer();
        // During startup the overview or a Shell grab can cover already
        // mapped tiles. Don't click until the fixture itself receives hits.
        const hit = global.stage.get_actor_at_pos(Clutter.PickMode.REACTIVE, x, y);
        const owner = hit
            ? global.get_window_actors().find(actor => actor.contains(hit))?.meta_window?.get_id() ?? null
            : null;
        const mode = Main.actionMode;
        const normal = mode === Shell.ActionMode.NORMAL;
        const overview = Main.overview.visible;
        const state = {serial: this.serial, events: this.events, x, y,
            hit: Boolean(hit), owner, mode, normal, overview,
            target: normal && !overview ? owner : null,
            alt: Boolean(mask & Clutter.ModifierType.MOD1_MASK),
            down: Boolean(mask & Clutter.ModifierType.BUTTON1_MASK)};
        if (GLib.file_test(this.path, GLib.FileTest.EXISTS)) {
            const [, bytes] = GLib.file_get_contents(this.path);
            GLib.unlink(this.path);
            const command = JSON.parse(new TextDecoder().decode(bytes));
            const now = GLib.get_monotonic_time();
            if (command.action === 'motion')
                this.pointer.notify_absolute_motion(now, command.x, command.y);
            else if (command.action === 'button')
                this.pointer.notify_button(now, 1,
                    command.pressed ? Clutter.ButtonState.PRESSED : Clutter.ButtonState.RELEASED);
            else if (command.action === 'alt' || command.action === 'escape')
                this.keyboard.notify_key(now, command.action === 'alt' ? 56 : 1, // evdev KEY_LEFTALT / KEY_ESC
                    command.pressed ? Clutter.KeyState.PRESSED : Clutter.KeyState.RELEASED);
            this.serial = command.serial;
        }
        return state;
    }

    close() {
        for (const id of this.signals)
            global.display.disconnect(id);
        this.pointer = null;
        this.keyboard = null;
    }
}
