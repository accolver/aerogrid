"""Operator-assisted recovery while one of three extended displays is unplugged."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

from daily import Session, cancel, foreground, partition, require, wait
from multi import topology, valid_anchor, visible_width


def reachable(frame, displays, title):
    x, y, w, h = frame
    for d in displays:
        left, top, width, height = d["area"]
        overlap = visible_width(frame, d["area"])
        bottom = min(y + h, top + height)
        if (top <= y and y + title <= bottom and overlap >= min(40, w)
                and 2 * overlap * (bottom - y) >= w * h):
            return True
    return False


def run(s):
    errors = []
    initial = topology(s, errors)
    require(not errors, str(errors))
    require(initial[0]["main"] and not initial[1]["main"], "main must be leftmost")
    surviving = {initial[0]["id"], initial[2]["id"]}
    s.add_pair()
    s.cli("balance-sizes")
    a, b, c, d = s.tiles(4, 1)
    s.cli("move-node-to-monitor", "--window-id", s.ids[c], 2)
    s.cli("focus-monitor", 2)
    minimize = os.environ.get("AEROGRID_EXPERIMENTAL_MINIMIZE") == "1"
    excluded = [c] if minimize else []
    if minimize or os.environ.get("AEROGRID_SETTLED_UNPLUG") == "1":
        s.observe("settled full tile", lambda: s.frames[c] == partition(initial[1]["area"], 1, 1)[0])
        print("BEFORE settled", s.frames[c], flush=True)
    s.cli("workspace", 12)
    if minimize and os.environ.get("AEROGRID_RAPID_TRANSFER") != "1":
        def settled():
            if not s.wal.exists():
                return False
            records = json.loads(s.wal.read_bytes())["entries"]
            return (s.records[c]["miniaturized"]
                    and any(e["handle"] == c and e["hide_method"] == "MacMinimized"
                            for e in records))

        s.observe("committed minimize before next command", settled, excluded)
    s.cli("move-node-to-monitor", "--window-id", s.ids[d], 2)
    s.cli("focus-monitor", 1)
    s.cli("balance-sizes")

    def notify(message):
        print(message, flush=True)
        (s.work / "prompt").write_text(message)

    def read_topology():
        foreground()
        reports = [json.loads(path.read_bytes()) for path in s.reports.values()]
        return reports[0]["displays"] if reports[0]["displays"] == reports[1]["displays"] else []

    def snapshot():
        for proc, report in s.snapshots.items():
            require(len(report["windows"]) == 2 and all(
                s.records[w["id"]]["pid"] == proc.pid for w in report["windows"]),
                "unexpected window or PID")
        screens = next(iter(s.snapshots.values()))["displays"]
        return screens if all(data["displays"] == screens for data in s.snapshots.values()) else []

    def entries():
        journal = json.loads(s.wal.read_bytes())
        require(journal["daemon_pid"] == daemon.pid, "wrong journal")
        records = {e["handle"]: e for e in journal["entries"]}
        require(len(records) == len(journal["entries"]) and all(
            w in s.records and e["pid"] == s.records[w]["pid"] for w, e in records.items()),
            "unexpected recovery identity")
        return records

    def visible(w, screens):
        return reachable(s.frames[w], screens, s.records[w]["titleBar"])

    daemon = s.children[0]

    def ready():
        records = entries()
        if set(records) != {c}:
            return False
        if minimize:
            return (records[c]["hide_method"] == "MacMinimized"
                    and records[c]["parked_corner_pos"] is None
                    and s.records[c]["miniaturized"]
                    and s.records[c]["frame"] == partition(initial[1]["area"], 1, 1)[0]
                    and s.frames[d] == partition(initial[1]["area"], 1, 1)[0]
                    and sorted([s.frames[a], s.frames[b]]) == partition(initial[0]["area"], 2, 1))
        pos = records[c]["parked_corner_pos"]
        return (s.frames[d] == partition(initial[1]["area"], 1, 1)[0]
                and sorted([s.frames[a], s.frames[b]]) == partition(initial[0]["area"], 2, 1)
                and s.frames[c][:2] == [pos["x"], pos["y"]]
                and valid_anchor(s.frames[c], initial, initial[1], pos, s.records[c]["titleBar"])
                and sum(visible_width(s.frames[c], m["frame"]) for m in initial) == 1)

    s.observe("verified hide and visible controls", ready, excluded)
    if minimize:
        print("CONFIRMED", entries(), s.records[c], flush=True)
        (s.work / "minimized.json").write_bytes(s.wal.read_bytes())
    width, height = initial[1]["area"][2:]
    orientation = "landscape" if width > height else "portrait" if height > width else "square"
    notify(f"Disconnect screen 2 ({orientation}, {width} × {height} usable) now")
    try:
        wait("display removed", lambda: 0 < len(read_topology()) < 3, s.children, 180)
        notify("Wait for recovery")
        require({m["id"] for m in read_topology()} == surviving, "wrong display removed")
        previous = None

        def stable():
            nonlocal previous
            screens = snapshot()
            if ({m["id"] for m in screens} != surviving
                    or s.cli("list-monitors", "--count") != "2"):
                return False
            state = (screens, s.frames.copy(), entries())
            old, previous = previous, state
            return (state == old and all(visible(w, screens) for w in (a, b))
                    and (s.records[c]["miniaturized"] and state[2].get(c, {}).get("hide_method")
                         == "MacMinimized" if minimize else
                         any(w in state[2] and not visible(w, screens) for w in (c, d))))

        s.observe("disconnected and stranded record identified", stable, excluded)
        before = s.frames.copy()
        screens = snapshot()
        controls = {w: before[w] for w in before if visible(w, screens)}
        parked = entries()
        require(previous == (screens, before, parked), "unstable pre-crash evidence")
        for w in set(before) - controls.keys():
            require(w in parked, "unreachable window without journal")
            x, y, width, height = before[w]
            area = sum(visible_width(before[w], m["area"]) *
                       max(0, min(y + height, m["area"][1] + m["area"][3])
                           - max(y, m["area"][1])) for m in screens)
            require(2 * area < width * height, "ambiguous offscreen evidence")
            pos = parked[w]["parked_corner_pos"]
            if (before[w][:2] != [pos["x"], pos["y"]]
                    or sum(visible_width(before[w], m["frame"]) for m in screens) != 1
                    or not any(valid_anchor(before[w], screens, m, pos, s.records[w]["titleBar"])
                               for m in screens)):
                # Recovery of an unexpectedly displaced window is still worth
                # exercising. The overall trial must fail even if it recovers.
                errors.append(f"post-unplug placement {before[w]} disagrees with {pos}")
                print(errors[-1], flush=True)
        (s.work / "parked.json").write_bytes(s.wal.read_bytes())
        print("BEFORE", before, "journal", entries(), flush=True)
        subprocess.run(["pgrep", "-P", str(daemon.pid), "-f", "/aerospaced-watchdog"],
                       check=True, timeout=2)
        foreground()
        require(daemon.peer() == daemon.pid and read_topology() == screens
                and entries() == parked, "session changed")
        daemon.kill()
        require(daemon.wait(5) == -9, "wrong exit")
        s.children.remove(daemon)
        s.observe("recovered while disconnected", lambda: snapshot() == screens and not s.wal.exists()
                  and all(visible(w, screens) for w in s.ids)
                  and all(s.frames[w] == frame for w, frame in controls.items()))
        wait("recovery exited", lambda: subprocess.run(
            ["pgrep", "-u", str(os.getuid()), "-ix", "AeroSpaceRS|aerospaced-watchdog"],
            stdout=subprocess.DEVNULL, timeout=2).returncode == 1, s.children, 12)
        require(read_topology() == screens, "reconnected before recovery exit")
        # The last successful sample can predate the recovery application's
        # exit. Establish a fresh baseline with no possible recovery writer.
        s.observe("stable after recovery exit", lambda: snapshot() == screens
                  and not s.wal.exists() and all(visible(w, screens) for w in s.ids)
                  and all(s.frames[w] == frame for w, frame in controls.items()))
        print("RESTORED", s.frames, flush=True)
    finally:
        foreground()
        if len(read_topology()) != 3:
            notify("Reconnect the external display now")
            wait("reconnected", lambda: len(read_topology()) == 3, s.children, 180)

    notify("Checking all windows")
    since = None
    previous_frames = s.frames.copy()
    first_failure = None

    def restored():
        nonlocal since, previous_frames, first_failure
        live = snapshot()
        if len(live) != 3 or {m["id"] for m in live} != {m["id"] for m in initial}:
            since = None
            return False
        if s.frames != previous_frames:
            changes = {w: [previous_frames[w], frame] for w, frame in s.frames.items()
                       if previous_frames[w] != frame}
            print("FRAME CHANGE", changes, flush=True)
            previous_frames = s.frames.copy()
        missing = {w: s.frames[w] for w in s.ids if not visible(w, live)}
        if missing and first_failure is None:
            first_failure = {"inaccessible": missing, "displays": live}
            (s.work / "first-inaccessible.json").write_text(json.dumps(first_failure))
            print("FIRST INACCESSIBLE", first_failure, flush=True)
        if missing or s.wal.exists():
            since = None
            return False
        if since is None:
            since = time.monotonic()
        return time.monotonic() - since >= 1

    s.observe("all four reachable after reconnect", restored)
    print("RECONNECTED", s.frames, flush=True)
    if first_failure:
        errors.append("transient inaccessible window after reconnect; see first-inaccessible.json")
    require(not errors, str(errors))


if __name__ == "__main__":
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    session = Session(*(Path(arg).resolve() for arg in sys.argv[1:]))
    try:
        (session.work / "prompt").write_text("Preparing the unplug test")
        session.start()
        run(session)
    finally:
        session.shutdown()
