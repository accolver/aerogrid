"""Three-display Aqua validation using independent AppKit frame observations."""
import json
from pathlib import Path
import signal
import subprocess
import sys

from daily import Session, at_corner, cancel, foreground, partition, require


def topology(s, errors):
    displays = next(iter(s.snapshots.values()))["displays"]
    require(len(displays) == len({d["id"] for d in displays}) == 3, "expected three screens")
    print("AppKit", displays, flush=True)
    expected = [f"{n}|{d['index']}|{str(d['main']).lower()}" for n, d in enumerate(displays, 1)]
    actual = s.cli("list-monitors", "--format",
                   "%{monitor-id}|%{monitor-appkit-nsscreen-screens-id}|%{monitor-is-main}")
    if actual.splitlines() != expected:
        # A format discrepancy must fail the suite without masking geometry results.
        errors.append(f"monitors {actual!r} != {expected}")
        print(errors[-1], flush=True)
    return displays


def placement(s, monitors, workspaces):
    actual = s.cli("list-windows", "--all", "--format",
                   "%{window-id-native}|%{monitor-id}|%{workspace}")
    expected = [f"{w}|{n}|{workspaces[w]}" for w, n in monitors.items()]
    return sorted(actual.splitlines()) == sorted(expected)


def nested(s, displays):
    s.add_pair()
    s.add_pair()
    s.cli("balance-sizes")
    a, b, c, d, e, f = s.tiles(6, 1)
    for top, extra in ((a, c), (d, f)):
        s.cli("join-with", "--window-id", s.ids[top], "right")
        s.focus(top)
        s.cli("join-with", "--window-id", s.ids[extra], "left")
        s.cli("join-with", "--window-id", s.ids[top], "down")
    s.cli("balance-sizes")
    s.cli("layout", "--window-id", s.ids[a], "h_accordion")
    s.focus(a)
    for step, n in enumerate((1, 2, 3, 2, 1, 3, 1)):
        if step:
            s.cli("move-workspace-to-monitor", n)
        display = displays[n - 1]
        tl, bl, tr, br = partition(display["area"], 2, 2)
        x, y, w, h = tl
        expected = {a: [x, y, w - 32, h], c: [x + 32, y, w - 32, h], b: bl, e: br}
        x, y, w, h = tr
        half = (w + 1) // 2
        expected[d] = [x, y, half - 4, h]
        expected[f] = [x + half + 4, y, w - half - 4, h]
        s.observe(f"nested accordion on {n}", lambda: s.frames == expected and s.keys == [a]
                  and all(w["screen"] == display["id"] for w in s.records.values()))
        require(placement(s, dict.fromkeys(expected, n), dict.fromkeys(expected, 1)),
                "workspace moved to wrong monitor")


def rect(r):
    return [r[k] for k in ("x", "y", "width", "height")]


def visible_width(frame, screen):
    x, y, w, h = frame
    left, top, width, height = screen
    if min(y + h, top + height) <= max(y, top):
        return 0
    return max(0, min(x + w, left + width) - max(x, left))


def valid_anchor(frame, displays, source, position, title_bar):
    if any(at_corner(frame, d["area"], position, title_bar) for d in displays):
        return True
    x, y, width, height = source["area"]
    # If neither lower corner is safe, an upper anchor avoids resizing on
    # a shorter display. Check both lower candidates independently.
    if frame[3] > height or not 0 < title_bar <= height or frame[1] != y:
        return False
    edges = (x - frame[2] + 1, x + width - 1)
    for edge in edges:
        lower = [edge, y + height - title_bar, *frame[2:]]
        if sum(visible_width(lower, d["frame"]) for d in displays) == 1:
            return False
    return frame[0] in edges


def controls(s, displays):
    recovery(s, displays, leave_visible=True)


def recovery(s, displays, leave_visible=False):
    s.add_pair()
    s.add_pair()
    s.cli("balance-sizes")
    order = s.tiles(6, 1)
    loc = {w: i // 2 + 1 for i, w in enumerate(order)}
    for w, n in loc.items():
        if n != 1:
            s.cli("move-node-to-monitor", "--window-id", s.ids[w], n)
    for n in (3, 2, 1):
        s.cli("focus-monitor", n)
        s.cli("balance-sizes")

    def pairs():
        return all(sorted(s.frames[w] for w in loc if loc[w] == n) == partition(d["area"], 2, 1)
                   and all(s.records[w]["screen"] == d["id"] for w in loc if loc[w] == n)
                   for n, d in enumerate(displays, 1))

    s.observe("three pairs", pairs)
    original = s.frames.copy()
    require(placement(s, loc, loc), "unexpected window assignments")
    for n in (1, 2, 3, 1):
        s.cli("focus-monitor", n)
        s.observe(f"focus monitor {n}", lambda: s.frames == original and len(s.keys) == 1
                  and loc[s.keys[0]] == n and s.cli("list-windows", "--focused", "--format",
                                                    "%{window-id-native}") == str(s.keys[0]))

    daemon = s.children[0]
    areas = {f"cg-display-{d['id']}": d["area"] for d in displays}
    hidden = set()

    def parked():
        doc = json.loads(s.wal.read_bytes())
        entries = {e["handle"]: e for e in doc["entries"]}
        if (doc["daemon_pid"] != daemon.pid or len(doc["monitors"]) != 3
                or {d["display_id"]: rect(d["visible_rect"]) for d in doc["monitors"]} != areas
                or entries.keys() != hidden or len(doc["entries"]) != len(hidden)):
            return False
        for w in loc:
            if w not in hidden:
                if s.frames[w] != original[w]:
                    return False
                continue
            e = entries[w]
            pos = e["parked_corner_pos"]
            if not (e["pid"] == s.records[w]["pid"] and rect(e["restore_rect"]) == original[w]
                    and s.frames[w] == [pos["x"], pos["y"], *original[w][2:]]
                    and valid_anchor(s.frames[w], displays, displays[loc[w] - 1], pos,
                                     s.records[w]["titleBar"])):
                return False
            widths = [visible_width(s.frames[w], d["frame"]) for d in displays]
            require(sum(widths) == 1, f"parked window {w} at {s.frames[w]} visible widths {widths}")
        return True

    for cumulative in ((True,) if leave_visible else (False, True)):
        for n in ((1, 3) if leave_visible else (1, 2, 3)):
            s.cli("focus-monitor", n)
            s.cli("workspace", (20 if cumulative else 10) + n)
            hidden.update(w for w in loc if loc[w] == n)
            s.observe(f"monitor {n}, {len(hidden)} parked", parked)
            require(placement(s, loc, loc), "hidden windows reassigned")
            if not cumulative:
                s.cli("workspace", n)
                s.observe(f"return to {n}", lambda: s.frames == original and (
                    not s.wal.exists() or not json.loads(s.wal.read_bytes())["entries"]))
                hidden.clear()

    require(all(d["displays"] == displays for d in s.snapshots.values()), "topology changed")
    evidence = s.wal.read_bytes()
    (s.work / "parked.json").write_bytes(evidence)
    print("PARKED", json.dumps({"frames": s.frames, "entries": json.loads(evidence)["entries"]}),
          flush=True)
    subprocess.run(["pgrep", "-P", str(daemon.pid), "-f", "/aerospaced-watchdog"],
                   check=True, timeout=2)
    foreground()
    require(daemon.peer() == daemon.pid, "daemon identity changed")
    daemon.kill()
    require(daemon.wait(5) == -9, "wrong exit")
    s.children.remove(daemon)
    s.observe("six window recovery", lambda: s.frames == original and pairs() and not s.wal.exists())


def main(work, binary, fixture):
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    errors = []
    for scenario in (nested, controls, recovery):
        folder = work / scenario.__name__
        folder.mkdir(mode=0o700)
        s = Session(folder, binary, fixture)
        try:
            s.start()
            displays = topology(s, errors)
            scenario(s, displays)
            require(all(d["displays"] == displays for d in s.snapshots.values()),
                    "display configuration changed")
        finally:
            s.shutdown()
        print(f"PASS group {scenario.__name__}", flush=True)
    require(not errors, str(errors))


if __name__ == "__main__":
    main(*(Path(arg).resolve() for arg in sys.argv[1:]))
