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
    s.parking()
    parked = s.frames.copy()
    marker = Path(str(s.reports[fixture]) + ".refuse")
    marker.touch()
    s.observe("one armed fixture", lambda: sum(w["refusing"] for w in s.records.values()) == 1)
    target, = [n for n, w in s.records.items() if w["refusing"]]
    control, = set(before) - {target}
    require(s.cli("list-windows", "--all", "--count") == "2", "unexpected desktop windows")
    s.cli("workspace", "1")

    def retained():
        doc = json.loads(s.wal.read_text())
        return (doc["daemon_pid"] == manager.pid and
                [(e["handle"], e["pid"]) for e in doc["entries"]] == [(target, fixture.pid)] and
                s.frames[target] == parked[target] and s.frames[control] == before[control])

    s.observe("only the refused window remains journaled",
              lambda: s.records[target]["refused"] > 0 and retained())
    require(s.records[target]["refusedAfterExit"] == 0, "unexpected post-exit evidence")
    journal = s.wal.read_bytes()
    watchdog = subprocess.check_output(
        ["pgrep", "-P", str(manager.pid), "-f", "/aerospaced-watchdog"], timeout=3, text=True)
    require(len(watchdog.split()) == 1 and manager.peer() == manager.pid, "wrong manager or watchdog")
    foreground()
    manager.kill()
    require(manager.wait(5) == -signal.SIGKILL, "wrong exit status")
    Path(str(s.reports[fixture]) + ".exited").touch(exist_ok=False)
    s.children.remove(manager)
    wait("watchdog recovery finished", lambda: subprocess.run(
        ["pgrep", "-u", str(os.getuid()), "-ix", "AeroSpaceRS|aerospaced-watchdog"],
        stdout=subprocess.DEVNULL, timeout=2).returncode == 1, s.children, 15)
    s.observe("watchdog attempted restore and preserved journal",
              lambda: s.records[target]["refusedAfterExit"] > 0 and retained())

    def replay(name):
        foreground()
        status = s.work / f"{name}.json"
        subprocess.run(["/usr/bin/open", "-g", "-n", "-W", s.binary.parents[1], "--args",
                        "--recover-only", "--socket", os.environ["AEROSPACE_SOCKET"],
                        "--wal-path", s.wal, "--status-file", status], timeout=15, check=True)
        return json.loads(status.read_text())

    failed = replay("refused")
    require(not failed["ok"] and failed["failed"] == 1 and failed["restored"] == 0
            and s.wal.read_bytes() == journal, f"unexpected failed recovery: {failed}")
    marker.unlink()
    s.observe("obstruction removed", lambda: not s.records[target]["refusing"] and retained())
    result = replay("retry")
    require(result["ok"] and result["restored"] == 1 and result["failed"] == 0, str(result))
    s.observe("exact restoration with unchanged control", lambda: s.frames == before and not s.wal.exists())


if __name__ == "__main__":
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    session = Session(*(Path(arg).resolve() for arg in sys.argv[1:]))
    try:
        trial(session)
    finally:
        session.shutdown()
