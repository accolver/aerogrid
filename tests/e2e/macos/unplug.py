"""Operator-assisted recovery while one of three extended displays is unplugged."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

from daily import Session, cancel, daemon_stopped, foreground, partition, require, wait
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


def check_fitted_placement(frame, is_visible, exact_park, errors):
    if is_visible:
        # Preserve it as a control through SIGKILL, then fail after reconnect.
        errors.append(f"reduced tile exposed before crash: {frame}")
    else:
        require(exact_park, "reduced tile moved to an unexpected anchor")


def completed_move(previous, current, screens):
    frame = current["frame"]
    return (current["id"] == previous["id"] and current["pid"] == previous["pid"]
            and current["moveCount"] > previous["moveCount"] and not current["mouseDown"]
            and not current["minimized"] and previous["frame"][:2] != frame[:2]
            and previous["frame"][2:] == frame[2:]
            and any(d["builtin"] and d["id"] == current["screen"]
                    and reachable(frame, [d], current["titleBar"]) for d in screens))


def controls_preserved(primary, live, controls, frames):
    # AppKit may renumber displays during a reconnect. Compare frames only
    # once the same primary and its coordinate space have returned.
    keys = ("id", "main", "frame", "area", "rotation", "scale")
    if not any(all(screen[k] == primary[k] for k in keys) for screen in live):
        return False
    for w, before in controls.items():
        require(frames[w] == before, f"control frame changed after reconnect: {w} {before} → {frames[w]}")
    return True


def run(s):
    errors = []
    initial = topology(s, errors)
    require(not errors, str(errors))
    require(initial[0]["main"] and not initial[1]["main"], "main must be leftmost")
    fitted = os.environ.get("AEROGRID_EXPERIMENTAL_RESIZE_PARK") == "1"
    operator_move = os.environ.get("AEROGRID_OPERATOR_MOVE") == "1"
    if operator_move:
        require(fitted and os.environ.get("AEROGRID_RETURN_ONLY") != "1"
                and os.environ.get("AEROGRID_CONNECTED_CRASH") != "1",
                "operator move requires a physical resize-park unplug trial")
    number = int(os.environ.get("AEROGRID_UNPLUG_MONITOR", "2"))
    require(number in (2, 3), "choose an external monitor")
    source = initial[number - 1]
    surviving = {m["id"] for m in initial if m != source}
    if fitted:
        require(initial[0]["builtin"] and not source["builtin"], "expected leftmost laptop")
        require(os.environ.get("AEROGRID_EXPERIMENTAL_MINIMIZE") != "1", "conflicting experiments")
    s.add_pair()
    s.cli("balance-sizes")
    a, b, c, d = s.tiles(4, 1)
    s.cli("move-node-to-monitor", "--window-id", s.ids[c], number)
    s.cli("focus-monitor", number)
    minimize = os.environ.get("AEROGRID_EXPERIMENTAL_MINIMIZE") == "1"
    excluded = [c] if minimize else []
    if minimize or fitted or os.environ.get("AEROGRID_SETTLED_UNPLUG") == "1":
        s.observe("settled full tile", lambda: s.frames[c] == partition(source["area"], 1, 1)[0])
        print("BEFORE settled", s.frames[c], flush=True)
    original = partition(source["area"], 1, 1)[0]

    def fitted_hide():
        journal = json.loads(s.wal.read_bytes())
        entry = next((e for e in journal["entries"] if e["handle"] == c), None)
        if not entry or not entry["parked_corner_pos"]:
            return False
        x, y, width, height = initial[0]["area"]
        w, h = min(width, original[2], 1200), min(height, original[3], 800)
        target = [x - w + 1, y + height - s.records[c]["titleBar"], w, h]
        return (journal["daemon_pid"] == s.children[0].pid
                and entry["pid"] == s.records[c]["pid"]
                and entry["hide_method"] == "CornerPark"
                and entry["restore_rect"] == dict(zip(("x", "y", "width", "height"), original))
                and entry["parked_size"] == {"width": w, "height": h}
                and entry["parked_corner_pos"] == {"x": target[0], "y": target[1]}
                and s.frames[c] == target and not s.records[c]["miniaturized"])

    if fitted and os.environ.get("AEROGRID_RETURN_ONLY") == "1":
        for _ in range(3):
            s.cli("workspace", 12)
            s.observe("exact reduced laptop park", fitted_hide)
            s.cli("workspace", number)
            s.observe("original size and cleared ownership", lambda: s.frames[c] == original
                      and (not s.wal.exists() or not json.loads(s.wal.read_bytes())["entries"]))
        return

    s.cli("workspace", 12)
    if fitted and os.environ.get("AEROGRID_RAPID_TRANSFER") != "1":
        s.observe("exact reduced laptop park", fitted_hide)
    if minimize and os.environ.get("AEROGRID_RAPID_TRANSFER") != "1":
        def settled():
            if not s.wal.exists():
                return False
            records = json.loads(s.wal.read_bytes())["entries"]
            return (s.records[c]["miniaturized"]
                    and any(e["handle"] == c and e["hide_method"] == "MacMinimized"
                            for e in records))

        s.observe("committed minimize before next command", settled, excluded)
    s.cli("move-node-to-monitor", "--window-id", s.ids[d], number)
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
        if set(records) != {c} or (fitted and not fitted_hide()):
            return False
        if minimize:
            return (records[c]["hide_method"] == "MacMinimized"
                    and records[c]["parked_corner_pos"] is None
                    and s.records[c]["miniaturized"]
                    and s.records[c]["frame"] == partition(source["area"], 1, 1)[0]
                    and s.frames[d] == partition(source["area"], 1, 1)[0]
                    and sorted([s.frames[a], s.frames[b]]) == partition(initial[0]["area"], 2, 1))
        pos = records[c]["parked_corner_pos"]
        return (s.frames[d] == partition(source["area"], 1, 1)[0]
                and sorted([s.frames[a], s.frames[b]]) == partition(initial[0]["area"], 2, 1)
                and s.frames[c][:2] == [pos["x"], pos["y"]]
                and valid_anchor(s.frames[c], initial, source, pos, s.records[c]["titleBar"])
                and sum(visible_width(s.frames[c], m["frame"]) for m in initial) == 1)

    s.observe("verified hide and visible controls", ready, excluded)
    if fitted:
        (s.work / "fitted.json").write_bytes(s.wal.read_bytes())
        print("FITTED", s.frames[c], flush=True)
    if minimize:
        print("CONFIRMED", entries(), s.records[c], flush=True)
        (s.work / "minimized.json").write_bytes(s.wal.read_bytes())

    def crash(parked, screens):
        subprocess.run(["pgrep", "-P", str(daemon.pid), "-f", "/aerogrid-watchdog"],
                       check=True, timeout=2)
        foreground()
        require(daemon.peer() == daemon.pid and read_topology() == screens
                and entries() == parked, "session changed")
        if operator_move:
            require(daemon_stopped(daemon), "daemon resumed before crash")
        daemon.kill()
        require(daemon.wait(5) == -9, "wrong exit")
        s.children.remove(daemon)

    def wait_for_exit():
        wait("recovery exited", lambda: subprocess.run(
            ["pgrep", "-u", str(os.getuid()), "-ix", "AeroGridDaemon|aerogrid-watchdog"],
            stdout=subprocess.DEVNULL, timeout=2).returncode == 1, s.children, 12)

    if fitted and os.environ.get("AEROGRID_CONNECTED_CRASH") == "1":
        notify("Testing recovery. Keep all displays connected.")
        controls = {w: s.frames[w] for w in (a, b, d)}
        crash(entries(), initial)
        wait_for_exit()
        s.observe("exact fitted crash restoration", lambda: snapshot() == initial
                  and not s.wal.exists() and s.frames[c] == original
                  and all(s.frames[w] == frame for w, frame in controls.items()))
        return

    width, height = source["area"][2:]
    orientation = "landscape" if width > height else "portrait" if height > width else "square"
    notify(f"Disconnect screen {number} ({orientation}, {width} × {height} usable) now")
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
        require(any(m["main"] and m["id"] == initial[0]["id"] for m in screens)
                and all(s.records[w]["screen"] == initial[0]["id"] for w in (a, b)),
                "expected both controls on the original primary")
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
        if fitted:
            require(c in parked and parked[c]["restore_rect"] ==
                    dict(zip(("x", "y", "width", "height"), original)), "lost original frame")
            print("FITTED AT CRASH", "visible control" if c in controls else "parked",
                  before[c], flush=True)
            if not operator_move:
                check_fitted_placement(before[c], c in controls, fitted_hide(), errors)
        if operator_move:
            require(c in controls and parked[c]["hide_method"] == "CornerPark"
                    and parked[c]["parked_size"] == dict(zip(("width", "height"), before[c][2:])),
                    "operator control requires an exposed reduced tile with live ownership")
            start = s.records[c]
            report = next(path for proc, path in s.reports.items() if proc.pid == start["pid"])

            def moved():
                foreground()
                return any(w["id"] == c and completed_move(start, w, screens)
                           for w in json.loads(report.read_bytes())["windows"])

            foreground()
            require(daemon.peer() == daemon.pid, "wrong daemon")
            daemon.send(signal.SIGSTOP)
            try:
                wait("daemon suspended", lambda: daemon_stopped(daemon), s.children, 4)
                notify(f"Drag the {before[c][2]} × {before[c][3]} window by its title bar. Release on the built-in display.")
                wait("operator title-bar move", moved, s.children, 150)
                notify("Checking recovery. Leave windows untouched.")
                s.observe("user-moved tile before crash", lambda: snapshot() == screens
                          and completed_move(start, s.records[c], screens)
                          and all(s.frames[w] == before[w] for w in before if w != c))
                controls[c] = s.frames[c]
                print("OPERATOR MOVED", c, controls[c], flush=True)
                crash(parked, screens)
            finally:
                if daemon.poll() is None:
                    daemon.send(signal.SIGCONT)
        else:
            crash(parked, screens)
        s.observe("recovered while disconnected", lambda: snapshot() == screens and not s.wal.exists()
                  and all(visible(w, screens) for w in s.ids)
                  and all(s.frames[w] == frame for w, frame in controls.items()))
        wait_for_exit()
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
    primary = next(m for m in screens if m["id"] == initial[0]["id"])
    fixed = {w: controls[w] for w in (a, b)}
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
        if operator_move:
            require(s.frames[c] == controls[c],
                    f"operator frame changed after reconnect: {controls[c]} → {s.frames[c]}")
        if not controls_preserved(primary, live, fixed, s.frames) or missing or s.wal.exists():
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
