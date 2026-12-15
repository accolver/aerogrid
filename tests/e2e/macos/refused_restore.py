"""Prove that an AX write leaving a fixture parked cannot consume recovery evidence."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

from daily import Session, cancel, foreground, require, wait


def trial(s):
    s.start()
    manager, fixture = s.children
    before = s.frames.copy()
    initial_moves = {n: w["moves"] for n, w in s.records.items()}
    s.parking()
    parked = s.frames.copy()
    initial = json.loads(s.wal.read_bytes())
    entries = {e["handle"]: e for e in initial["entries"]}
    require(initial["daemon_pid"] == manager.pid and len(initial["entries"]) == 2
            and entries.keys() == before.keys(), "wrong initial journal")
    for n, entry in entries.items():
        rect = entry["restore_rect"]
        require(entry["pid"] == fixture.pid and entry["hide_method"] == "CornerPark"
                and [rect[k] for k in ("x", "y", "width", "height")] == before[n],
                "journal does not match fixture identity and original frame")
    marker = Path(str(s.reports[fixture]) + ".refuse")
    marker.touch()
    s.observe("one armed fixture", lambda: sum(w["refusing"] for w in s.records.values()) == 1)
    target, = [n for n, w in s.records.items() if w["refusing"]]
    control, = set(before) - {target}
    require(s.cli("list-windows", "--all", "--count") == "2", "unexpected desktop windows")

    def control_counts():
        w = s.records[control]
        return w["moves"], w["resizes"]

    parked_moves = control_counts()[0]
    require(parked_moves > initial_moves[control], "control did not report parking")

    def evidence(stage, doc):
        # Successful runs delete the private work directory. Never dump the raw WAL.
        print("RECOVERY " + json.dumps({
            "controlMovesAndResizes": control_counts(),
            "stage": stage, "target": target, "control": control, "frames": s.frames,
            "refused": s.records[target]["refused"],
            "refusedAfterExit": s.records[target]["refusedAfterExit"],
            "wal_seq": doc["wal_seq"] if doc else None,
            "entries": [{k: e[k] for k in ("handle", "pid", "restore_rect", "parked_corner_pos")}
                        for e in doc["entries"]] if doc else [],
        }), flush=True)

    evidence("armed", initial)
    armed_count = s.records[target]["refused"]
    s.cli("workspace", "1")

    def retained(raw):
        doc = json.loads(raw)
        return (doc["daemon_pid"] == manager.pid and
                doc["entries"] == [entries[target]] and
                s.frames[target] == parked[target] and s.frames[control] == before[control])

    s.observe("only the refused window remains journaled",
              lambda: s.records[target]["refused"] > armed_count and retained(s.wal.read_bytes()))
    require(s.records[target]["refusedAfterExit"] == 0, "unexpected post-exit evidence")
    baseline = control_counts()
    require(baseline[0] > parked_moves, "control did not report unhide")
    watchdog = subprocess.check_output(
        ["pgrep", "-P", str(manager.pid), "-f", "/aerospaced-watchdog"], timeout=3, text=True)
    require(len(watchdog.split()) == 1 and manager.peer() == manager.pid, "wrong manager or watchdog")
    journal = s.wal.read_bytes()
    require(retained(journal), "target changed before crash")
    snapshot = json.loads(journal)
    evidence("before-kill", snapshot)
    foreground()
    manager.kill()
    require(manager.wait(5) == -signal.SIGKILL, "wrong exit status")
    Path(str(s.reports[fixture]) + ".exited").touch(exist_ok=False)
    s.children.remove(manager)
    wait("watchdog recovery finished", lambda: subprocess.run(
        ["pgrep", "-u", str(os.getuid()), "-ix", "AeroSpaceRS|aerospaced-watchdog"],
        stdout=subprocess.DEVNULL, timeout=2).returncode == 1, s.children, 15)

    def unchanged():
        return control_counts() == baseline and s.wal.read_bytes() == journal and retained(journal)

    s.observe("watchdog attempted restore and preserved journal",
              lambda: s.records[target]["refusedAfterExit"] > 0 and unchanged())
    evidence("watchdog", snapshot)
    watchdog_count = s.records[target]["refusedAfterExit"]

    def replay(name):
        foreground()
        status = s.work / f"{name}.json"
        subprocess.run(["/usr/bin/open", "-g", "-n", "-W", s.binary.parents[1], "--args",
                        "--recover-only", "--socket", os.environ["AEROSPACE_SOCKET"],
                        "--wal-path", s.wal, "--status-file", status], timeout=15, check=True)
        report = json.loads(status.read_text())
        require(report["wal_seq"] == snapshot["wal_seq"]
                and report["skipped_visible"] == report["skipped_stale_pid"] == 0,
                f"{name}: wrong journal or skipped entry")
        return report

    failed = replay("refused")
    require(not failed["ok"] and failed["failed"] == 1 and failed["restored"] == 0
            and s.wal.read_bytes() == journal, f"unexpected failed recovery: {failed}")
    s.observe("manual recovery attempted another refused write",
              lambda: s.records[target]["refusing"] and unchanged()
              and s.records[target]["refusedAfterExit"] > watchdog_count)
    evidence("manual-refusal", snapshot)
    marker.unlink()
    s.observe("obstruction removed", lambda: not s.records[target]["refusing"] and unchanged())
    result = replay("retry")
    require(result["ok"] and result["restored"] == 1 and result["failed"] == 0, str(result))
    s.observe("exact restoration with unchanged control", lambda: s.frames == before and not s.wal.exists())
    require(control_counts() == baseline, "visible control moved or resized during recovery")
    evidence("restored", None)


if __name__ == "__main__":
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    session = Session(*(Path(arg).resolve() for arg in sys.argv[1:]))
    try:
        trial(session)
    finally:
        session.shutdown()
    print("PASS: refused restore and cleanup")
