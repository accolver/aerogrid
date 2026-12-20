"""#35: interrupt KWin disable or workspace return with an owned show pending."""

import json
import os
from pathlib import Path
import time


def instrument():
    work = Path(os.environ["XDG_RUNTIME_DIR"])
    if (not work.match("/tmp/aerogrid-test.*/run") or work.resolve() != work
            or work.parent.stat().st_uid != os.getuid() or work.parent.stat().st_mode & 0o077
            or Path(os.environ["XDG_DATA_HOME"]) != work.parent / "data"
            or os.environ["XDG_CURRENT_DESKTOP"] != "KDE"):
        raise RuntimeError("requires the private KWin runner")
    scripts = work.parent / "data/kwin/scripts"
    bridge = scripts / "aerospace-rs/contents/ui/main.qml"
    observer = scripts / "ag-observer/contents/ui/main.qml"

    def inject(path, anchor, code):
        if path.resolve() != path:
            raise RuntimeError("unexpected script symlink")
        text = path.read_text()
        if text.count(anchor) != 1:
            raise RuntimeError(f"expected one {anchor!r} in {path}")
        path.write_text(text.replace(anchor, code))

    # Keep the event loop and normal long poll alive. Delivery is acknowledged,
    # but no native write or FrameApplied can happen for the withheld op.
    inject(bridge, "id: root\n", """id: root
    property var held: null
    function trace(stage, restored) {
        console.log("AG-CUT:" + JSON.stringify({
            stage, restored, bridge: root.bridgeId, connected: root.connected,
            armed: disconnectRestoreTimer.running, owned: Object.keys(root.hiddenSavedFlags),
            id: held.internal_id, show: held.tx_gen, unhide: held.unhide,
            hide: held.hide,
            minimized: root.trackedWindows[held.internal_id].minimized
        }))
    }
""")
    mode = os.environ["AEROGRID_KWIN_MID_SHOW"]
    if mode in ("partial", "partial-before", "no-receipt"):
        from kwin_partial import install
        install(bridge, inject, mode == "no-receipt")
    else:
        inject(bridge, "root.restoreOwned(win, id, () => live(previous));", """
                        // Reconnect snapshots reset the live registration's txGen.
                        root.held = {internal_id: op.internal_id, tx_gen: op.tx_gen,
                                     unhide: op.unhide, hide: saved.hideGen}
                        root.trace("held", 0)
                        return
""")
    inject(bridge, "root.connected = true;", """
            if (root.held && !root.connected) root.trace("reconnected", 0)
            root.connected = true;""")
    inject(bridge, "disconnectRestoreTimer.start();", """disconnectRestoreTimer.start();
            if (root.held) root.trace("armed", 0)""")
    inject(bridge, "                root.restoreAllHiddenSync();",
           """                const count = root.restoreAllHiddenSync();
                if (root.held) {
                    root.trace("fired", count)
                    root.held = null
                }""")
    # Independent native signal counters catch changes reversed between samples.
    inject(observer, "property int seq: 0", """property int seq: 0
    property var changes: ({})""")
    inject(observer, "const r = win.frameGeometry", """
                const uuid = String(win.internalId)
                if (!changes[uuid]) {
                    const counts = {frame: 0, minimized: 0, flags: 0}
                    win.frameGeometryChanged.connect(() => counts.frame++)
                    win.minimizedChanged.connect(() => counts.minimized++)
                    win.skipPagerChanged.connect(() => counts.flags++)
                    win.skipTaskbarChanged.connect(() => counts.flags++)
                    win.skipSwitcherChanged.connect(() => counts.flags++)
                    changes[uuid] = counts
                }
                const r = win.frameGeometry""")
    inject(observer, "id: String(win.internalId)", "id: uuid, changes: changes[uuid]")


def interrupt(before, manager, fixture, wal, snapshot, query, wait, children):
    try:
        run(before, manager, fixture, wal, snapshot, query, wait, children)
    finally:
        if manager.poll() is None:
            manager.kill()
            manager.wait(timeout=5)
        if os.environ["AEROGRID_KWIN_MID_SHOW"] == "partial-before":
            # Never disarm a live writer. Preserve regular files for failure diagnostics.
            for suffix in (".pending", ".arm"):
                Path(str(wal) + suffix).unlink(missing_ok=True)


def run(before, manager, fixture, wal, snapshot, query, wait, children):
    mode = os.environ["AEROGRID_KWIN_MID_SHOW"]
    control, target = sorted(before["windows"], key=lambda w: w["title"])
    if target["flags"] != [False, False, True] or any(w["minimized"] for w in before["windows"]):
        raise RuntimeError("missing seeded target or visible control")
    rows = query("list-windows", "--workspace", "1", "--pid", str(fixture.pid),
                 "--format", "%{window-id-native}|%{window-id}")
    ids = dict(row.split("|") for row in rows.splitlines())
    if mode in ("partial", "partial-before", "no-receipt"):
        from kwin_partial import partial
        query("focus", "--window-id", ids[str(control["handle"])])
        return partial(before, manager, fixture, wal, snapshot, query, wait, children, mode)
    query("move-node-to-workspace", "--window-id", ids[str(target["handle"])], "--fail-if-noop", "2")
    x, y, width, height = before["area"]
    expanded = [x + 8, y + 8, width - 16, height - 16]

    def native():
        data = snapshot()
        if not data or data["instance"] != before["instance"] or data["area"] != before["area"]:
            raise RuntimeError("lost fixture, observer or output")
        windows = {w["id"]: w for w in data["windows"]}
        a, b = windows[target["id"]], windows[control["id"]]
        if (a["frame"] != target["frame"] or a["changes"]["frame"] != target["changes"]["frame"]
                or b["minimized"] or b["flags"] != control["flags"]):
            raise RuntimeError(f"unexpected native state: {data}")
        return data["seq"], a, b

    def hidden():
        seq, a, b = native()
        raw = wal.read_bytes()
        doc = json.loads(raw)
        if (seq > before["seq"] and a["minimized"] and a["flags"] == [True] * 3
                and b["frame"] == expanded and b["changes"]["frame"] > control["changes"]["frame"]
                and a["changes"]["minimized"] == target["changes"]["minimized"] + 1
                and doc["daemon_pid"] == manager.pid and len(doc["entries"]) == 1):
            entry, = doc["entries"]
            if (entry["pid"] == fixture.pid and entry["handle"] == target["handle"]
                    and entry["hide_method"] == "WaylandMinimize"):
                return seq, a, b, raw

    parked, owned, visible, original = wait("one WAL hide and expanded control", hidden, children)
    initial = json.loads(original)
    # Keep the old inode alive through SIGKILL, so a replacement cannot reuse it.
    saved = wal.parent / "mid-original.json"
    saved.hardlink_to(wal)
    if saved.read_bytes() != original:
        raise RuntimeError("journal changed while arming the cut")
    if mode == "before":
        os.mkfifo(str(wal) + ".arm")
    query("enable", "off")

    def checkpoint(stage, previous):
        lines = (wal.parent / "shell.log").read_text(errors="replace").splitlines()
        cuts = [json.loads(line.split("AG-CUT:", 1)[1]) for line in lines if "AG-CUT:" in line]
        expected = ["held", "armed", "fired"][:["held", "armed", "fired"].index(stage) + 1]
        if len(cuts) < len(expected):
            return None
        cut = cuts[-1]
        fired = stage == "fired"
        if ([c["stage"] for c in cuts] != expected or cut["id"] != target["id"]
                or not cut["unhide"] or not 0 < cut["hide"] < cut["show"]
                or any(c[k] != cut[k] for c in cuts for k in ("bridge", "id", "hide", "show"))
                or cut["connected"] != (stage == "held") or (not fired and cut["armed"] != (stage == "armed"))
                or cut["minimized"] == fired or cut["restored"] != int(fired)
                or cut["owned"] != ([] if fired else [target["id"]])):
            raise RuntimeError(f"unexpected KWin transition: {cuts}")
        # Require an independent sample emitted after this exact bridge event.
        if "AG-FRAMES:" not in "\n".join(lines).rsplit("AG-CUT:", 1)[1]:
            return None
        seq, a, b = native()
        if (b["frame"] != expanded or b["changes"] != visible["changes"]
                or a["minimized"] == fired or a["flags"] != (target if fired else owned)["flags"]
                or a["changes"]["minimized"] != owned["changes"]["minimized"] + int(fired)):
            raise RuntimeError(f"native mutation at {stage}: {a}, {b}")
        return (seq, cut) if seq > previous else None

    wait("owned show withheld on live bridge", lambda: checkpoint("held", parked), children)
    # A receipt-gated writer may have nothing to publish. Give the old writer
    # time to prune, without waiting indefinitely for a rename on a fixed build.
    deadline = time.monotonic() + 2
    marker = Path(str(wal) + ".pending")

    def pending():
        held = checkpoint("held", parked)
        if not held:
            return None
        path = wal
        if mode == "before" and marker.is_symlink():
            path = marker.readlink()
            if path.parent != wal.parent or not path.name.startswith(f".recovery.json.tmp.{manager.pid}."):
                raise RuntimeError("unexpected WAL rename source")
        raw = path.read_bytes()
        doc = json.loads(raw)
        if (doc["daemon_pid"] != manager.pid or doc["wal_seq"] < initial["wal_seq"]
                or len(doc["blake3_hex"]) != 64 or doc["entries"] not in ([], initial["entries"])):
            raise RuntimeError("unexpected WAL identity or contents")
        if doc["wal_seq"] == initial["wal_seq"]:
            if path == wal and raw == original:
                if time.monotonic() < deadline:
                    return None
                return held, wal, None
            raise RuntimeError("stale prune candidate")
        if path.samefile(saved):
            raise RuntimeError("expected a separate WAL inode")
        return held, path, raw

    (held, cut), path, prune = wait("owned show withheld with " + mode + " WAL probe", pending, children)
    replaced = mode == "live" and prune is not None
    boundary = ("post-rename" if replaced else "pre-rename") if prune else "no-rename"
    published = prune if replaced else original
    journal = json.loads(published)
    candidate = json.loads(prune) if prune else None
    if prune:
        (wal.parent / "mid-candidate.json").write_bytes(prune)
    (wal.parent / "mid-published.json").write_bytes(published)
    probe_inode = path.stat().st_ino

    def verify_files():
        if (saved.read_bytes() != original or wal.read_bytes() != published
                or saved.samefile(wal) == replaced
                or (mode == "before" and marker.is_symlink() != (prune is not None))
                or (prune and path.read_bytes() != prune) or path.stat().st_ino != probe_inode):
            raise RuntimeError("unexpected WAL replacement")

    verify_files()
    # Bracket a fresh native sample with reads of the same published bytes.
    confirmed, _ = wait("native target still hidden after WAL read",
                        lambda: checkpoint("held", held), children, 2)
    verify_files()
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("expected daemon SIGKILL")
    children.remove(manager)
    verify_files()
    armed, _ = wait("disconnect timer armed with target still hidden",
                    lambda: checkpoint("armed", confirmed), children, 3)
    restored, result = wait("watchdog restored original flags and frames without control changes",
                            lambda: checkpoint("fired", armed), children, 7)
    verify_files()
    print("KWin mid-show SIGKILL:", json.dumps({
        "mode": mode, "hide": cut["hide"], "show": cut["show"], "timer_restored": result["restored"],
        "seq": [parked, held, confirmed, armed, restored], "target": target["id"], "control": control["id"],
        "wal_seq": [initial["wal_seq"], journal["wal_seq"]], "handle": target["handle"],
        "boundary": boundary, "candidate_seq": candidate["wal_seq"] if candidate else None,
        "candidate_entries": len(candidate["entries"]) if candidate else None,
        "replaced": not saved.samefile(wal), "bridge": cut["bridge"],
        "retained_entries": len(journal["entries"]), "hidden_flags": owned["flags"],
        "frames": [target["frame"], expanded], "flags": [target["flags"], control["flags"]],
        "control_changes": 0,
    }), flush=True)
    if journal["entries"] != initial["entries"]:
        raise RuntimeError("premature WAL prune: owned KWin target still minimized before SIGKILL")


if __name__ == "__main__":
    instrument()
