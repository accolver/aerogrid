"""Physical title-bar drag checks on disposable Aqua with the multi-display fixture."""
import json
from pathlib import Path
import signal
import sys

import daily
from daily import Session, cancel, foreground, partition, require, wait
from multi import topology


def run(s):
    errors = []
    displays = topology(s, errors)
    require(not errors, "unexpected display order")
    left, right = s.tiles(2, 1)
    original = s.frames.copy()
    s.focus(right)
    report = next(iter(s.reports.values()))

    def prompt(message, predicate):
        print(message, flush=True)
        (s.work / "prompt").write_text(message)
        previous = None

        def changed():
            nonlocal previous
            foreground()
            rows = json.loads(report.read_bytes())["windows"]
            frames = {w["id"]: w["frame"] for w in rows}
            if previous != frames:
                print(frames, flush=True)
                previous = frames
            return frames.keys() == s.ids.keys() and predicate(frames)

        wait(message, changed, s.children, 120)
        s.observe(message, lambda: predicate(s.frames))

    def layout():
        rows = s.cli("list-windows", "--all", "--format", "%{window-id-native}|%{window-layout}")
        return dict(row.split("|") for row in rows.splitlines())[str(right)]

    prompt("Drag right title bar onto left tile and release",
           lambda f: f[right] == original[left] and f[left] == original[right])
    s.focus(right)
    prompt("Option-drag left tile down. Release Option FIRST.",
           lambda f: f[right][1] > original[left][1] + 50
           and f[left] == partition(s.area, 1, 1)[0] and layout() == "floating")
    before = s.frames[right]
    prompt("Drag the floating title bar to the right",
           lambda f: f[right][0] > before[0] + 80 and layout() == "floating")
    prompt("Press Option-Shift-semicolon, then F",
           lambda f: layout() == "h_tiles" and s.cli("list-modes", "--current") == "main"
           and sorted(f.values()) == sorted(original.values()))
    s.focus(right)
    side = "LEFT" if s.frames[right] == original[left] else "RIGHT"
    prompt(f"Drag {side} title bar to middle screen",
           lambda f: f[right] == partition(displays[1]["area"], 1, 1)[0]
           and f[left] == partition(s.area, 1, 1)[0])


if __name__ == "__main__":
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    daily.CONFIG = daily.CONFIG.replace("alt-shift-s =", "alt-shift-semicolon =").replace(
        "esc = 'mode main'", "f = ['layout floating tiling', 'mode main']")
    session = Session(*(Path(arg).resolve() for arg in sys.argv[1:4]))
    try:
        (session.work / "prompt").write_text("Preparing. Keep displays connected.")
        session.start()
        run(session)
    finally:
        session.shutdown()
