// Disposable Shell observer. Never import the bridge or invoke its handlers.
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

// Shell can temporarily disable later extensions when removing the bridge.
// Preserve input receipts and actor identities across that rebase.
const actors = new WeakMap();
let seq = 0;
let serial = 0;

export default class ModalObserver extends Extension {
    enable() {
        const dir = GLib.get_user_runtime_dir();
        const [, bytes] = GLib.file_get_contents('/proc/self/cmdline');
        const argv = new TextDecoder().decode(bytes).split('\0');
        if (GLib.getenv('AEROGRID_MODAL') !== '1' ||
            !/^\/tmp\/aerogrid-test\.\w{8}\/run$/.test(dir) ||
            GLib.file_read_link('/proc/self') !== GLib.getenv('AEROGRID_HEADLESS_PID') ||
            !argv.includes('--headless') || !argv.includes('--virtual-monitor') ||
            !argv.includes('--no-x11') || !argv.includes('aerogrid-test'))
            throw new Error('Modal input requires the private headless compositor');

        // Preserve startup progress separately: only frames.json can signal
        // readiness, and a failing first sample may never produce that file.
        let lastPhase;
        const progress = phase => {
            if (phase !== lastPhase) {
                GLib.file_set_contents(`${dir}/modal-startup.json`, JSON.stringify({
                    phase, starting: Boolean(Main.layoutManager._startingUp),
                    overview: Main.overview.visible, mode: Main.actionMode,
                }));
                lastPhase = phase;
            }
        };
        progress('keyboard');
        const backend = global.stage.context?.get_backend?.() ?? Clutter.get_default_backend();
        const keyboard = backend.get_default_seat().create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        this.timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            // Dismissing Overview during startup can leave the Shell cover
            // intercepting input. Keep reporting later mode changes on rebase.
            if (seq === 0 && Main.layoutManager._startingUp) {
                progress('startup');
                return GLib.SOURCE_CONTINUE;
            }
            if (Main.overview.visible)
                Main.overview.hide();
            if (seq === 0 && (Main.overview.visible || Main.actionMode !== Shell.ActionMode.NORMAL)) {
                progress('overview');
                return GLib.SOURCE_CONTINUE;
            }
            if (seq === 0)
                progress('grab');
            const grab = global.stage.get_grab_actor();
            if (grab && !actors.has(grab))
                actors.set(grab, seq + 1);
            if (seq === 0)
                progress('bindings');
            const state = {
                seq: ++seq, serial, depth: Main.modalCount, grab: actors.get(grab) ?? 0,
                grabbed: global.stage.is_grabbed,
                focused: grab !== null && grab === global.stage.get_key_focus(),
                ready: !Main.overview.visible && Main.actionMode === Shell.ActionMode.NORMAL,
                // Mutter expects XKB keycodes (evdev KEY_S + 8).
                main: global.display.get_keybinding_action(31 + 8, Clutter.ModifierType.MOD1_MASK) !== Meta.KeyBindingAction.NONE,
            };
            GLib.file_set_contents(`${dir}/frames.json`, JSON.stringify(state));
            const path = `${dir}/key`;
            if (GLib.file_test(path, GLib.FileTest.EXISTS)) {
                const [, request] = GLib.file_get_contents(path);
                GLib.unlink(path);
                // Fixed evdev chords only: Left Alt + S, H, Escape.
                const keys = new Map([['enter', [56, 31]], ['next', [35]], ['exit', [1]]])
                    .get(new TextDecoder().decode(request));
                const held = [];
                try {
                    for (const key of keys) {
                        keyboard.notify_key(GLib.get_monotonic_time(), key, Clutter.KeyState.PRESSED);
                        held.push(key);
                    }
                } finally {
                    for (const key of held.reverse())
                        keyboard.notify_key(GLib.get_monotonic_time(), key, Clutter.KeyState.RELEASED);
                }
                serial++;
            }
            return GLib.SOURCE_CONTINUE;
        });
    }

    disable() {
        if (this.timer)
            GLib.Source.remove(this.timer);
        this.timer = 0;
    }
}
