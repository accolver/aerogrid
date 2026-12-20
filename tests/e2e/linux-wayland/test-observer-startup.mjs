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
