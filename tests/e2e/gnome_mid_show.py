"""#35: interrupt a GNOME show before native dispatch or before WAL publication."""

import json
import os


def interrupt(before, manager, fixture, wal, snapshot, query, wait, children, set_bridge):
    target, control = before["windows"]
    rows = query("list-windows", "--workspace", "1", "--pid", str(fixture.pid),
                 "--format", "%{window-id-native}|%{window-id}")
    ids = dict(row.split("|") for row in rows.splitlines())
    query("move-node-to-workspace", "--window-id", ids[str(target["id"])], "2")
    x, y, w, h = before["area"]
    expanded = [x + 8, y + 8, w - 16, h - 16]

    def parked():
        data = snapshot()
        if not data or not data.get("midShow"):
            return None
        a, b = data["windows"]
        cut = data["midShow"]
        journal = json.loads(wal.read_bytes())
        entries = journal["entries"]
        if (cut["connected"] and cut["show"] is None and cut["owned"] == [target["id"]]
                and a["id"] == cut["id"] == target["id"] and a["minimized"]
                and a["frame"] == target["frame"] and b["id"] == control["id"]
                and not b["minimized"] and b["frame"] == expanded
                and journal["daemon_pid"] == manager.pid and len(entries) == 1
                and entries[0]["handle"] == target["id"] and entries[0]["pid"] == fixture.pid
                and entries[0]["hide_method"] == "WaylandMinimize"):
            return data, entries

    initial, entries = wait("owned hide, sole WAL entry and visible control", parked, children)
    hide = initial["midShow"]["hide"]
    changes = initial["windows"][1]["changes"]
    if changes <= control["changes"] or initial["windows"][0]["changes"] <= target["changes"]:
        raise RuntimeError("observer missed control expansion or target minimize")

    if os.getenv("AEROGRID_GNOME_REPLACE") == "1":
        from gnome_replacement import interrupt_replacement
        return interrupt_replacement(before, initial, entries, manager, wal, snapshot,
                                     wait, children, set_bridge)

    def sample():
        data = snapshot()
        if not data:
            raise RuntimeError("lost fixture during show")
        a, b = data["windows"]
        cut = data["midShow"]
        if (a["id"] != target["id"] or a["frame"] != target["frame"]
                or b["id"] != control["id"] or b["frame"] != expanded
                or b["minimized"] or b["changes"] != changes
                or cut["hide"] != hide or cut["id"] != target["id"]):
            raise RuntimeError(f"native identity, geometry or control changed: {data}")
        return data

    if os.getenv("AEROGRID_GNOME_PRUNE") == "1":
        from gnome_prune import interrupt_prune
        return interrupt_prune(initial, entries, manager, wal, sample, query, wait, children)

    query("enable", "off")

    def blocked():
        data = sample()
        cut = data["midShow"]
        if (data["seq"] > initial["seq"] and cut["connected"] and not cut["armed"]
                and cut["timerRestored"] is None and cut["show"] and cut["show"] > hide
                and cut["owned"] == [target["id"]] and data["windows"][0]["minimized"]):
            return data

    pending = wait("newer owned ShowAndMove withheld on live stream", blocked, children)
    raw = wal.read_bytes()
    journal = json.loads(raw)
    if journal["daemon_pid"] != manager.pid or journal["entries"] != entries:
        raise RuntimeError("WAL lost pending show before SIGKILL")
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("expected daemon SIGKILL")
    children.remove(manager)

    def recovery(previous, fired):
        data = sample()
        cut = data["midShow"]
        if fired and cut["firedUs"] is not None:
            if cut["armedUs"] != previous["midShow"]["armedUs"]:
                raise RuntimeError("disconnect timer replaced during recovery")
            if cut["firedUs"] - cut["armedUs"] < 3_000_000:
                raise RuntimeError("premature GNOME restoration before three-second grace")
        if (data["seq"] > previous["seq"] and cut["disconnected"]
                and cut["show"] == pending["midShow"]["show"]
                and cut["armedUs"] is not None and (cut["firedUs"] is not None) == fired
                and cut["timerFailed"] == (0 if fired else None)
                and cut["armed"] != fired and cut["timerRestored"] == (1 if fired else None)
                and cut["owned"] == ([] if fired else [target["id"]])
                and data["windows"][0]["minimized"] != fired):
            if wal.read_bytes() != raw:
                raise RuntimeError("journal changed after SIGKILL")
            return data

    armed = wait("hidden after exit with disconnect timer armed",
                 lambda: recovery(pending, False), children, 3)
    restored = wait("timer restored exact frames without control mutations",
                    lambda: recovery(armed, True), children, 7)
    print("Mid-show SIGKILL:", json.dumps({
        "hide": hide, "show": pending["midShow"]["show"], "wal_seq": journal["wal_seq"],
        "retained_handle": entries[0]["handle"], "control": control["id"],
        "timer_restored": restored["midShow"]["timerRestored"],
        "grace_us": restored["midShow"]["firedUs"] - armed["midShow"]["armedUs"],
        "control_changes": restored["windows"][1]["changes"] - changes,
        "seq": [d["seq"] for d in (initial, pending, armed, restored)],
        "frames": [w["frame"] for w in restored["windows"]],
    }), flush=True)
