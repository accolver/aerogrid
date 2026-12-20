"""#35: kill the private daemon between replacement hide and its two receipts."""

import json
import os
from pathlib import Path

from kwin_reload import script_toggle


def instrument():
    work = Path(os.environ["XDG_RUNTIME_DIR"])
    if (not work.match("/tmp/aerogrid-test.*/run") or work.resolve() != work
            or work.parent.stat().st_uid != os.getuid() or work.parent.stat().st_mode & 0o077
            or Path(os.environ["XDG_DATA_HOME"]) != work.parent / "data"
            or os.environ["XDG_CURRENT_DESKTOP"] != "KDE"):
        raise RuntimeError("requires private KWin")

    def inject(name, anchor, replacement):
        path = work.parent / "data/kwin/scripts" / name / "contents/ui/main.qml"
        if path.resolve() != path:
            raise RuntimeError("unexpected script symlink")
        text = path.read_text()
        if text.count(anchor) != 1:
            raise RuntimeError(f"expected one {anchor!r} in {path}")
        path.write_text(text.replace(anchor, replacement))

    # Both instances load the same source. Only the second starts with mapped clients.
    bridge = "aerospace-rs"
    inject(bridge, "id: root\n", """id: root
    property bool replacement: false
    property bool holding: false
    property bool blockedPush: false
    property bool ownerSeen: false
    property bool lost: false
    property double sentAck: 0
    property string target: ""
    function trace(stage, count) {
        const saved = root.hiddenSavedFlags[root.target]
        console.log("AG-HANDOFF:" + JSON.stringify({
            stage, count, bridge: root.bridgeId, epoch: root.daemonEpoch,
            id: root.target, saved, owned: Object.keys(root.hiddenSavedFlags),
            connected: root.connected, armed: disconnectRestoreTimer.running,
            ack: root.lastAckSeq, sent: root.sentAck, blockedPush: root.blockedPush,
            pending: root.pendingEvents.filter(e => e.type === "WindowHidden")
        }))
    }
    Timer {
        id: probe
        interval: 50
        onTriggered: owner.call()
    }
    KWin.DBusCall {
        id: owner
        service: "org.freedesktop.DBus"
        path: "/org/freedesktop/DBus"
        dbusInterface: "org.freedesktop.DBus"
        method: "NameHasOwner"
        arguments: ["org.aerospace_rs.KWinBridge"]
        onFailed: () => root.trace("probe-error")
        onFinished: (args) => {
            if (!args || args.length !== 1 || typeof args[0] !== "boolean") {
                root.trace("invalid-owner")
            } else if (args[0]) {
                if (!root.ownerSeen) root.trace("held")
                root.ownerSeen = true
                probe.start()
            } else if (root.ownerSeen) {
                root.lost = true
                root.trace("lost")
                root.startPoll()
            } else root.trace("early-loss")
        }
    }
""")
    inject(bridge, "root.trackWindow(existing[i], false);", """
            if (existing[i].caption === "AeroGridFixture-1") root.replacement = true
            root.trackWindow(existing[i], false);""")
    inject(bridge, "saved.epoch = epoch;", """saved.epoch = epoch;
                    root.target = h.internal_id
                    root.holding = root.replacement
                    root.trace(root.holding ? "new" : "old")""")
    inject(bridge, "pollCall.call();", "root.sentAck = req.last_ack_seq; pollCall.call();")
    inject(bridge, "function flushEvents() {", """function flushEvents() {
        if (root.holding) {
            root.blockedPush = true
            return
        }""")
    inject(bridge, "function startPoll() {", """function startPoll() {
        if (root.holding && !root.lost) {
            probe.start()
            return
        }""")
    inject(bridge, "root.connected = true;", """if (root.holding) root.trace("unexpected-poll")
            root.connected = true;""")
    inject(bridge, "disconnectRestoreTimer.start();", """disconnectRestoreTimer.start();
            // Reconnect attempts can rearm an empty timer after successful recovery.
            if (root.outstandingRestores()) root.trace("armed")""")
    inject(bridge, "                root.restoreAllHiddenSync();",
           """                const owned = root.outstandingRestores()
                if (owned) root.trace("firing")
                const restored = root.restoreAllHiddenSync()
                if (owned || restored) root.trace("fired", restored)""")
    inject(bridge, "\n        root.restoreAllHiddenSync();",
           """\n        root.trace("unloaded", root.restoreAllHiddenSync());""")

    inject("ag-observer", "property int seq: 0", """property int seq: 0
    property var changes: ({})""")
    inject("ag-observer", "const r = win.frameGeometry", """
                const key = String(win.internalId)
                if (!changes[key]) {
                    const c = {frame: 0, minimize: 0, task: 0, switcher: 0, pager: 0, focus: 0}
                    win.frameGeometryChanged.connect(() => c.frame++)
                    win.minimizedChanged.connect(() => c.minimize++)
                    win.skipTaskbarChanged.connect(() => c.task++)
                    win.skipSwitcherChanged.connect(() => c.switcher++)
                    win.skipPagerChanged.connect(() => c.pager++)
                    win.activeChanged.connect(() => c.focus++)
                    changes[key] = c
                }
                const r = win.frameGeometry""")
    inject("ag-observer", "id: String(win.internalId)", "id: key, changes: changes[key]")


def interrupt(before, manager, fixture, wal, snapshot, query, wait, children):
    toggle = script_toggle(wal.parent, wait, children)
    control, target = sorted(before["windows"], key=lambda w: w["title"])
    if target["flags"] != [False, False, True] or control["flags"] != [False] * 3:
        raise RuntimeError("missing seeded target or control")
    rows = query("list-windows", "--workspace", "1", "--pid", str(fixture.pid),
                 "--format", "%{window-id-native}|%{window-id}")
    ids = dict(row.split("|") for row in rows.splitlines())
    query("move-node-to-workspace", "--window-id", ids[str(target["handle"])], "--fail-if-noop", "2")
    x, y, width, height = before["area"]
    expanded = [x + 8, y + 8, width - 16, height - 16]
    visible = None
    stages = ["old", "unloaded", "new", "held", "lost", "armed", "firing", "fired"]

    def observe(stage, previous, edges):
        log = (wal.parent / "shell.log").read_text(errors="replace")
        cuts = [json.loads(line.split("AG-HANDOFF:", 1)[1]) for line in log.splitlines()
                if "AG-HANDOFF:" in line]
        expected = stages[:stages.index(stage) + 1]
        if len(cuts) < len(expected):
            return None
        if [c["stage"] for c in cuts] != expected:
            raise RuntimeError(f"unexpected handoff: {cuts}")
        if "AG-FRAMES:" not in log.rsplit("AG-HANDOFF:", 1)[1]:
            return None
        data = snapshot()
        if not data or data["instance"] != before["instance"] or data["area"] != before["area"]:
            raise RuntimeError("lost fixture, observer or output")
        if data["seq"] <= previous:
            return None
        b, a = sorted(data["windows"], key=lambda w: w["title"])
        for current, original in ((b, control), (a, target)):
            if any(current[k] != original[k] for k in ("id", "pid", "title")):
                raise RuntimeError(f"replaced client: {current}")
        hidden = edges % 2 == 1
        if visible is None and (b["frame"] != expanded or not b["focused"]):
            return None
        deltas = {k: a["changes"][k] - target["changes"][k] for k in target["changes"]}
        if (a["frame"] != target["frame"] or a["focused"] or a["minimized"] != hidden
                or a["flags"] != ([True] * 3 if hidden else target["flags"])
                or any(deltas[k] != edges for k in ("minimize", "task", "switcher"))
                or deltas["pager"] or deltas["frame"]
                or b["minimized"] or b["flags"] != control["flags"]
                or any(b["changes"][k] != control["changes"][k] for k in ("minimize", "task", "switcher", "pager"))
                or (visible is not None and b != visible)):
            raise RuntimeError(f"unexpected native changes at {stage}: {data}")
        old = cuts[0]
        for i, cut in enumerate(cuts):
            released = cut["stage"] in ("unloaded", "fired")
            if (cut["id"] != target["id"] or not old["epoch"] or cut["epoch"] != old["epoch"]
                    or cut["bridge"] != cuts[0 if i < 2 else 2]["bridge"]
                    or cut["owned"] != ([] if released else [target["id"]])
                    or cut.get("count", 0) != int(released)
                    or cut["connected"] != (i < 5) or cut["armed"] != (i == 5)):
                raise RuntimeError(f"unexpected ownership: {cuts}")
            if not released:
                saved = cut["saved"]
                if ([saved[k] for k in ("skipTaskbar", "skipSwitcher", "skipPager")] != target["flags"]
                        or saved["epoch"] != old["epoch"] or saved["hideGen"] <= 0
                        or (i >= 2 and saved != cuts[2]["saved"])):
                    raise RuntimeError(f"unexpected saved state: {cut}")
            if i in (3, 4):
                new = cuts[2]
                if (new["bridge"] == old["bridge"] or not cut["blockedPush"]
                        or not cut["sent"] < cut["ack"] == new["ack"] or cut["saved"] != new["saved"]
                        or new["saved"]["hideGen"] <= old["saved"]["hideGen"]
                        or cut["pending"] != [{"type": "WindowHidden", "internal_id": target["id"],
                                              "tx_gen": new["saved"]["hideGen"]}]):
                    raise RuntimeError(f"unproven replacement barrier: {cuts}")
        return data["seq"], b, cuts

    def sample(stage, previous, edges):
        return wait("replacement " + stage, lambda: observe(stage, previous, edges), children, 7)

    def journal():
        raw = wal.read_bytes()
        doc = json.loads(raw)
        entry, = doc["entries"]
        if (doc["daemon_pid"] != manager.pid or entry["pid"] != fixture.pid
                or entry["handle"] != target["handle"] or entry["hide_method"] != "WaylandMinimize"
                or [entry["restore_rect"][k] for k in ("x", "y", "width", "height")] != target["frame"]
                or len(doc["blake3_hex"]) != 64):
            raise RuntimeError(f"unexpected journal: {doc}")
        return doc["wal_seq"], raw

    parked, visible, _ = sample("old", before["seq"], 1)
    initial, original = journal()
    saved = wal.parent / "original.json"
    saved.hardlink_to(wal)
    toggle(False)
    shown, _, _ = sample("unloaded", parked, 2)
    baseline, unloaded = journal()
    if not saved.samefile(wal) or unloaded != original:
        raise RuntimeError("journal changed on unload")
    toggle(True)
    held, _, _ = sample("held", shown, 3)
    fresh, published = journal()
    published_link = wal.parent / "replacement.json"
    published_link.hardlink_to(wal)
    if not 0 < initial == baseline < fresh or saved.samefile(wal):
        raise RuntimeError(f"stale WAL: {initial}, {baseline}, {fresh}")
    for window in (control, target):
        row = query("list-windows", "--workspace", "1" if window is control else "2",
                    "--pid", str(fixture.pid), "--format", "%{window-id-native}")
        if row != str(window["handle"]):
            raise RuntimeError(f"unexpected replacement handle: {row}")
    if query("list-windows", "--focused", "--format", "%{window-id-native}") != str(control["handle"]):
        raise RuntimeError("control lost CLI focus")

    def verify():
        if not published_link.samefile(wal) or wal.read_bytes() != published or saved.read_bytes() != original:
            raise RuntimeError("replacement journal changed")

    confirmed, _, _ = sample("held", held, 3)
    verify()
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("expected daemon SIGKILL")
    children.remove(manager)
    verify()
    armed, _, _ = sample("armed", confirmed, 3)
    restored, _, cuts = sample("fired", armed, 4)
    verify()
    print("KWin replacement SIGKILL:", json.dumps({
        "bridges": [cuts[i]["bridge"] for i in (0, 2)], "epoch": cuts[0]["epoch"],
        "hide": [cuts[i]["saved"]["hideGen"] for i in (0, 2)], "wal": [initial, baseline, fresh],
        "target": target["id"], "control": control["id"], "frames": [target["frame"], expanded],
        "seq": [parked, shown, held, confirmed, armed, restored], "control_changes": 0,
        "timer_restored": cuts[-1]["count"],
    }), flush=True)


if __name__ == "__main__":
    instrument()
