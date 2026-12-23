"""Interactive Dock restore and user re-minimize across a daemon crash (#58)."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

from daily import Session, cancel, foreground, partition, require, wait
from multi import topology


def run(s, monitor, mode):
    suspended = mode != "live"
    errors = []
    screens = topology(s, errors)
    require(not errors and monitor in (2, 3), "expected external monitor 2 or 3")
    control, tile = s.tiles(2, 1)
    daemon = s.children[0]
    s.cli("move-node-to-monitor", "--window-id", s.ids[tile], monitor)
    s.cli("focus-monitor", monitor)
    target = partition(screens[monitor - 1]["area"], 1, 1)[0]
    s.observe("full tile", lambda: s.frames[tile] == target)
    s.cli("workspace", 12)

    def confirmed():
        journal = json.loads(s.wal.read_bytes())
        if journal["daemon_pid"] != daemon.pid or len(journal["entries"]) != 1:
            return False
        record = journal["entries"][0]
        return (record["handle"] == tile and record["pid"] == s.records[tile]["pid"]
                and record["hide_method"] == "MacMinimized"
                and s.records[tile]["miniaturized"] and s.records[tile]["frame"] == target)

    s.observe("confirmed manager minimize", confirmed, [tile])
    original = s.wal.read_bytes()
    (s.work / "confirmed.json").write_bytes(original)

    def prompt(message, expected):
        (s.work / "prompt").write_text(message)
        print(message, flush=True)

        def changed():
            foreground()
            report = json.loads(next(iter(s.reports.values())).read_bytes())
            return any(w["id"] == tile and w["pid"] == s.records[tile]["pid"]
                       and w["miniaturized"] == expected for w in report["windows"])

        wait(message, changed, s.children, 150)

    def stopped():
        result = subprocess.run(["/bin/ps", "-p", str(daemon.pid), "-o", "state="],
                                capture_output=True, text=True, check=True, timeout=2)
        return result.stdout.strip().startswith("T")

    foreground()
    require(daemon.peer() == daemon.pid, "wrong daemon")
    if suspended:
        daemon.send(signal.SIGSTOP)
    try:
        if suspended:
            wait("daemon suspended", stopped, s.children, 4)
        if mode != "manager":
            prompt("Restore the minimized fixture from the Dock now.", False)
            s.observe("user restored", lambda: not s.records[tile]["miniaturized"])
            prompt("Click the yellow minimize button on the restored window.", True)
            s.observe("user minimized", lambda: s.records[tile]["miniaturized"], [tile])
        (s.work / "prompt").write_text("Checking recovery. Leave windows untouched.")
        if suspended:
            # Compare the two histories only when the original manager record
            # and the pre-crash native window state still agree.
            s.observe("same minimized window and journal record before crash", confirmed, [tile])
            require(json.loads(s.wal.read_bytes())["entries"] == json.loads(original)["entries"],
                    "journal record changed during suspension")
            require(stopped(), "daemon resumed before crash")
        before = s.frames[control]
        if s.wal.exists():
            (s.work / "before-crash.json").write_bytes(s.wal.read_bytes())
        subprocess.run(["pgrep", "-P", str(daemon.pid), "-f", "/aerogrid-watchdog"],
                       check=True, timeout=2)
        foreground()
        require(daemon.peer() == daemon.pid, "daemon changed")
        daemon.kill()
        require(daemon.wait(5) == -9, "wrong exit")
        s.children.remove(daemon)
    finally:
        if suspended and daemon.poll() is None:
            daemon.send(signal.SIGCONT)

    wait("recovery exited", lambda: subprocess.run(
        ["pgrep", "-u", str(os.getuid()), "-ix", "AeroGridDaemon|aerogrid-watchdog"],
        stdout=subprocess.DEVNULL, timeout=2).returncode == 1, s.children, 15)
    if mode == "manager":
        s.observe("manager minimize reversed", lambda: s.frames[tile] == target
                  and s.frames[control] == before and not s.wal.exists())
        return
    s.observe("user minimize preserved", lambda: s.records[tile]["miniaturized"]
              and s.frames[control] == before and not s.wal.exists(), [tile])


if __name__ == "__main__":
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    require(os.environ.get("AEROGRID_EXPERIMENTAL_MINIMIZE") == "1", "experiment required")
    require(sys.argv[5:] in (["manager"], ["live"], ["suspended"]),
            "choose manager, live or suspended")
    session = Session(*(Path(arg).resolve() for arg in sys.argv[1:4]))
    try:
        (session.work / "prompt").write_text("Preparing. Leave cables connected.")
        session.start()
        run(session, int(sys.argv[4]), sys.argv[5])
    finally:
        session.shutdown()
