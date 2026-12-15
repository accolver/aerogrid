"""Native Space transitions and process churn on a disposable Aqua desktop."""
import json
from pathlib import Path
import signal
import sys

from daily import Session, cancel, foreground, require, wait
from desktop import close


def fullscreen(s):
    s.add_pair()
    s.cli("balance-sizes")
    anchor, target, _, _ = s.tiles(4, 1)
    s.focus(anchor)
    s.focus(target)
    original, area = s.frames.copy(), s.area
    fixture, = [p for p in s.reports if p.pid == s.records[target]["pid"]]

    def transition(active):
        foreground()
        data = json.loads(s.reports[fixture].read_bytes())
        rows = {w["id"]: w for w in data["windows"] if w["pid"] == fixture.pid}
        if rows.keys() != {n for n, w in s.records.items() if w["pid"] == fixture.pid}:
            return False
        window = rows[target]
        # Other windows may be ordered out on a different Space during entry.
        return (window["entered"] == 1 and window["exited"] == int(not active)
                and window["fullscreen"] == active and window["key"] and not window["minimized"]
                and all(not w["fullscreen"] and w["entered"] == w["exited"] == 0
                        for n, w in rows.items() if n != target))

    for active, arg in ((True, "on"), (False, "off")):
        s.cli("macos-native-fullscreen", "--window-id", s.ids[target], arg)
        wait(f"AppKit fullscreen {arg}", lambda: transition(active), s.children, 10)

    # Upstream inserts after the remaining MRU tile. A root append would move
    # the second tile to the fourth position even though the grid looks correct.
    s.observe("fullscreen return after MRU tile", lambda:
              s.frames == original and s.area == area and s.keys == [target])
    for n, window in s.records.items():
        require(not window["fullscreen"]
                and window["entered"] == window["exited"] == int(n == target),
                "unexpected Space transition in a fixture window")
    require(s.cli("list-windows", "--focused", "--format", "%{window-id-native}") == str(target),
            "lost CLI focus after fullscreen")
    ids = s.cli("list-windows", "--workspace", "1", "--format", "%{window-id-native}")
    require(set(map(int, ids.splitlines())) == original.keys(), "changed workspace membership")


def auxiliary(s):
    fixture, = s.reports
    marker = Path(str(s.reports[fixture]) + ".aux")
    original = s.frames.copy()
    baseline = {n: (w["moves"], w["resizes"]) for n, w in s.records.items()}
    expected = {n: (key, fixture.pid, "h_tiles") for n, key in s.ids.items()}

    def matches(kind):
        require(all((w["moves"], w["resizes"]) == baseline[n]
                    for n, w in s.records.items()), "auxiliary window changed tile geometry")
        data = s.snapshots[fixture]
        active = {k for k, shown in data["auxiliary"].items() if shown}
        if active != ({kind} if kind else set()) or s.frames != original:
            return False
        rows = s.cli("list-windows", "--all", "--format",
                     "%{window-id-native}|%{window-id}|%{app-pid}|%{window-layout}").splitlines()
        managed = {}
        for row in rows:
            native, key, pid, layout = row.split("|")
            managed[int(native)] = (int(key), int(pid), layout)
        if len(managed) != len(rows):
            return False
        if kind == "panel":
            panel = data["panelID"]
            if panel <= 0 or panel in expected or panel not in managed:
                return False
            key, pid, layout = managed.pop(panel)
            if pid != fixture.pid or key in s.ids.values() or layout != "floating":
                return False
        return managed == expected

    for kind in ("sheet", "popover", "panel"):
        marker.write_text(kind)
        s.observe(f"{kind} preserves tiles", lambda: matches(kind))
        marker.unlink()
        s.observe(f"{kind} dismissed", lambda: matches(""))


def churn(s):
    original = s.ids.copy()
    for i in range(12):
        extra = s.add_pair()
        if i % 3 == 0:
            s.tiles(4, 1)
        s.cli("layout", "--root", "v_tiles")
        close(extra)
        s.children.remove(extra)
        del s.reports[extra]
        s.ids = original.copy()
        s.cli("layout", "--root", "h_tiles")
        s.cli("balance-sizes")
        s.tiles(2, 1)
        ids = s.cli("list-windows", "--all", "--format", "%{window-id-native}")
        require(set(map(int, ids.splitlines())) == original.keys(), "stale or lost native IDs")


if __name__ == "__main__":
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    work, binary, fixture = (Path(arg).resolve() for arg in sys.argv[1:])
    for scenario in (auxiliary, fullscreen, churn):
        folder = work / scenario.__name__
        folder.mkdir(mode=0o700)
        session = Session(folder, binary, fixture)
        try:
            session.start()
            scenario(session)
        finally:
            session.shutdown()
        print(f"PASS: {scenario.__name__}", flush=True)
