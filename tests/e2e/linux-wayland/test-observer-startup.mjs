// Replay the GNOME 48 startup ordering from #139 at the Shell API boundary.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {runInNewContext} from 'node:vm';

let tick;
const frames = [];
const area = {x: 0, y: 32, width: 1280, height: 768};
const Main = {
    actionMode: 0,
    layoutManager: {_startingUp: true, primaryIndex: 0, monitors: [area]},
    overview: {visible: true, hide() { this.visible = false; }},
};
const GLib = {
    getenv: key => key === 'AEROGRID_GESTURES' ? '1' : null,
    get_user_runtime_dir: () => '/run',
    build_filenamev: parts => parts.join('/'),
    timeout_add: (_, __, callback) => { tick = callback; },
    file_set_contents: (_, text) => frames.push(JSON.parse(text)),
    SOURCE_CONTINUE: true,
};
const global = {
    workspace_manager: {get_workspace_by_index: () => ({get_work_area_for_monitor: () => area})},
    get_window_actors: () => [],
};
const source = readFileSync(new URL('./observer.js', import.meta.url), 'utf8');
runInNewContext(source.replace(/^import .*;$/gm, '').replace('export default ', '') +
    '\nnew Observer().enable();', {
    Main, GLib, global, Shell: {ActionMode: {NORMAL: 1}},
    Extension: class {}, VirtualInput: class { sample() { return {mode: Main.actionMode}; } },
});

assert.equal(tick(), true);
assert.equal(Main.overview.visible, true, 'observer interrupted Shell startup');
assert.equal(frames.length, 0);
Main.layoutManager._startingUp = false;
Main.actionMode = 2; // Overview owns the grab until hide completes.
tick();
assert.equal(Main.overview.visible, false);
Main.actionMode = 0;
tick();
assert.equal(frames.length, 0, 'bridge enabled before normal mode');
Main.actionMode = 1;
tick();
assert.equal(frames[0].seq, 1);
Main.actionMode = 0;
tick();
assert.equal(frames[1].input.mode, 0, 'lost post-startup failure diagnostics');

// The modal fixture runs its own observer, including across bridge replacement.
frames.length = 0;
Main.layoutManager._startingUp = true;
Main.overview.visible = true;
const modal = readFileSync(new URL('./modal.js', import.meta.url), 'utf8');
const phases = [];
const backend = {get_default_seat: () => ({create_virtual_device: () => ({})})};
runInNewContext(modal.replace(/^import .*;$/gm, '').replace('export default ', '') +
    '\nnew ModalObserver().enable();', {
    Main, Extension: class {}, TextDecoder,
    Shell: {ActionMode: {NORMAL: 1}}, Meta: {KeyBindingAction: {NONE: 0}},
    Clutter: {InputDeviceType: {KEYBOARD_DEVICE: 1}, ModifierType: {MOD1_MASK: 8}},
    global: {
        stage: {context: {get_backend: () => backend}, get_grab_actor: () => null},
        display: {get_keybinding_action: () => 1},
    },
    GLib: {
        ...GLib, getenv: key => ({AEROGRID_MODAL: '1', AEROGRID_HEADLESS_PID: '123'})[key],
        file_set_contents(path, text) {
            if (path.endsWith('/modal-startup.json'))
                phases.push(JSON.parse(text).phase);
            else
                GLib.file_set_contents(path, text);
        },
        get_user_runtime_dir: () => '/tmp/aerogrid-test.abcdefgh/run',
        file_read_link: () => '123', FileTest: {EXISTS: 1}, file_test: () => false,
        file_get_contents: () => [true, Buffer.from('--headless\0--virtual-monitor\0--no-x11\0aerogrid-test\0')],
    },
});
assert.equal(tick(), true);
assert.equal(Main.overview.visible, true, 'modal observer interrupted Shell startup');
assert.deepEqual(phases, ['keyboard', 'startup']);
assert.equal(frames.length, 0);
Main.layoutManager._startingUp = false;
Main.actionMode = 2;
tick();
assert.equal(Main.overview.visible, false);
assert.equal(frames.length, 0);
Main.actionMode = 1;
tick();
assert.equal(frames[0].seq, 1);
assert.equal(frames[0].ready, true);
Main.actionMode = 0;
tick();
assert.equal(frames[1].ready, false);
assert.deepEqual(phases, ['keyboard', 'startup', 'overview', 'grab', 'bindings']);
