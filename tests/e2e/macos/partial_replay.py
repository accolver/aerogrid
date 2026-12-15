"""Replay genuine recovery evidence after a client stalls, resumes and exits."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

from daily import Session, at_corner, cancel, foreground, near, partition, require, wait


def blocked_replace(s):
    # Only the trial's new journal directory changes permissions. Reports,
    # socket and configuration must stay writable throughout this check.
    folder = s.work / "wal"
    folder.mkdir(mode=0o700)
    s.wal = folder / "recovery.json"
    s.start()
    manager, fixture = s.children
    moved, left = s.tiles(2, 1)
    s.cli("move-node-to-workspace", "--window-id", s.ids[moved], "--focus-follows-window", "2")

    def covered(doc, ids):
        return (doc["daemon_pid"] == manager.pid and len(doc["entries"]) == len(ids)
                and {e["handle"] for e in doc["entries"]} == ids
                and all(e["pid"] == fixture.pid and e["hide_method"] == "CornerPark"
                        and at_corner(s.frames[e["handle"]], s.area, e["parked_corner_pos"],
                                      s.records[e["handle"]]["titleBar"]) for e in doc["entries"]))

    s.observe("one parked sibling", lambda:
              near(s.frames[moved], partition(s.area, 1, 1)[0])
              and covered(json.loads(s.wal.read_bytes()), {left}))
    raw = s.wal.read_bytes()
    first = json.loads(raw)
    require(covered(first, {left}), "lost first record")
    frames = s.frames.copy()
    counts = {n: (w["moves"], w["resizes"]) for n, w in s.records.items()}

    def preserved():
        # Missing WAL is a failure even if a later sample sees it again.
        try:
            intact = s.wal.read_bytes() == raw
        except OSError as error:
            raise AssertionError("lost existing journal") from error
        require(intact and s.frames == frames and all(
            (w["moves"], w["resizes"]) == counts[n] for n, w in s.records.items()),
            "blocked replacement changed journal or native windows")
        return True

    try:
        folder.chmod(0o500)
        try:
            (folder / "probe").touch(exist_ok=False)
        except PermissionError:
            pass
        else:
            raise AssertionError("directory remained writable")
        s.cli("workspace", "3")
        require(s.cli("list-workspaces", "--focused", "--format", "%{workspace}") == "3",
                "workspace switch failed")
        # Ten fresh 100 ms observations extend beyond the coordinator WAL timeout.
        for _ in range(5):
            s.observe("protected existing record and visible window", preserved)
        s.cli("workspace", "2")
        s.observe("original workspace visible", lambda: s.frames == frames)
    finally:
        folder.chmod(0o700)
    s.cli("workspace", "3")

    def replaced():
        doc = json.loads(s.wal.read_bytes())
        return (covered(doc, {left, moved}) and doc["wal_seq"] > first["wal_seq"]
                and first["entries"][0] in doc["entries"])

    s.observe("both windows covered after writes resume", replaced)
    s.cli("workspace", "2")
    s.observe("only the parked sibling remains journaled after return", lambda:
              s.frames == frames and covered(json.loads(s.wal.read_bytes()), {left}))


def trial(s):
    s.start()
    manager, client = s.children
    control = s.add_pair()
    s.cli("balance-sizes")
    s.tiles(4, 1)
    original = s.frames.copy()
    s.parking()
    raw = s.wal.read_bytes()
    doc = json.loads(raw)
    entries = doc["entries"]
    require(doc["daemon_pid"] == manager.pid and len(entries) == 4
            and {e["handle"] for e in entries} == original.keys(), "unexpected journal")
    for proc in (client, control):
        group = [e for e in entries if e["pid"] == proc.pid]
        require(len(group) == 2 and len({e["process_start_time"] for e in group}) == 1
                and group[0]["process_start_time"] > 0, "invalid process identity")
        for e in group:
            n = e["handle"]
            require(s.records[n]["pid"] == proc.pid
                    and [e["restore_rect"][k] for k in ("x", "y", "width", "height")] == original[n],
                    "wrong original frame or owner")

    def inactive():
        foreground()
        return subprocess.run(["pgrep", "-u", str(os.getuid()), "-ix",
                               "AeroSpaceRS|aerospaced-watchdog"],
                              stdout=subprocess.DEVNULL, timeout=2).returncode == 1

    foreground()
    manager.terminate()
    require(manager.wait(12) == 0, "shutdown failed")
    s.children.remove(manager)
    wait("daemon and watchdog exited", inactive, s.children, 12)
    s.observe("graceful restore", lambda: s.frames == original and not s.wal.exists())
    Path(str(s.reports[control]) + ".move").touch(exist_ok=False)

    def moved():
        changed = [n for n in original if original[n] != s.frames[n]]
        return (len(changed) == 1 and s.records[changed[0]]["pid"] == control.pid
                and abs(s.frames[changed[0]][0] - original[changed[0]][0]) == 40
                and s.frames[changed[0]][1:] == original[changed[0]][1:])

    s.observe("user moved one control", moved)
    baseline = {n: (frame, s.records[n]["moves"], s.records[n]["resizes"])
                for n, frame in s.frames.items()}

    def unchanged():
        return all((frame, s.records[n]["moves"], s.records[n]["resizes"]) == baseline[n]
                   for n, frame in s.frames.items())

    copy = s.work / "replay.wal"

    def replay(name, failed, visible, stale):
        foreground()
        status = s.work / f"{name}.json"
        require(copy.read_bytes() == raw and not status.exists(), "wrong replay input")
        subprocess.run(["/usr/bin/open", "-g", "-n", "-W", s.binary.parents[1], "--args",
                        "--recover-only", "--socket", os.environ["AEROSPACE_SOCKET"],
                        "--wal-path", copy, "--status-file", status], timeout=15, check=True)
        wait(name, lambda: status.exists() and inactive(), s.children, 5)
        report = json.loads(status.read_bytes())
        require(report["wal_seq"] == doc["wal_seq"] and report["ok"] == (failed == 0)
                and report["exit_code"] == (2 if failed else 0)
                and report["restored"] == 0 and report["failed"] == failed
                and report["skipped_visible"] == visible and report["skipped_stale_pid"] == stale,
                f"{name}: wrong recovery counts")
        require(copy.read_bytes() == raw if failed else not copy.exists(), "wrong journal state")
        print(f"{name}: failed={failed} visible={visible} stale={stale}", flush=True)

    def stopped():
        return subprocess.check_output(["ps", "-o", "state=", "-p", str(client.pid)],
                                       text=True, timeout=2).strip().startswith("T")

    copy.write_bytes(raw)
    foreground()
    try:
        client.send_signal(signal.SIGSTOP)
        wait("client stopped", stopped, s.children, 2)
        replay("unresponsive", 2, 2, 0)
        require(stopped(), "client resumed prematurely")
    finally:
        client.send_signal(signal.SIGCONT)
    s.observe("partial recovery preserved controls", unchanged)
    replay("resumed", 0, 4, 0)
    s.observe("retry preserved all user frames", unchanged)

    foreground()
    client.terminate()
    require(client.wait(5) in (0, -signal.SIGTERM), "unexpected fixture exit")
    s.children.remove(client)
    del s.reports[client]
    s.ids = {n: key for n, key in s.ids.items() if s.records[n]["pid"] == control.pid}
    require(len(s.ids) == 2, "wrong surviving pair")
    copy.write_bytes(raw)
    replay("terminated", 0, 2, 2)
    s.observe("surviving controls unchanged", unchanged)


if __name__ == "__main__":
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    work, binary, fixture = (Path(arg).resolve() for arg in sys.argv[1:])
    for name, scenario in (("write", blocked_replace), ("replay", trial)):
        folder = work / name
        folder.mkdir(mode=0o700)
        session = Session(folder, binary, fixture)
        try:
            scenario(session)
        finally:
            session.shutdown()
