"""Replay genuine recovery evidence after a client stalls, resumes and exits."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

from daily import Session, cancel, foreground, require, wait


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
    session = Session(*(Path(arg).resolve() for arg in sys.argv[1:]))
    try:
        trial(session)
    finally:
        session.shutdown()
