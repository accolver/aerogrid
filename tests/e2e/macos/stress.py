"""Rapid workspace churn on a disposable, single-display Aqua desktop."""
import json
from pathlib import Path
import signal
import subprocess
import sys

from daily import Session, cancel, foreground, require, wait


def stress(s):
    original = s.frames.copy()
    daemon = s.children[0]
    events = s.work / "subscribe.jsonl"
    foreground()
    with events.open("w") as out:
        subscriber = subprocess.Popen([s.binary / "aerospace", "subscribe",
                                       "focused-workspace-changed"], stdout=out)
    s.children.append(subscriber)
    expected = [("1", "1")]

    def delivered():
        actual = []
        for line in events.read_text().splitlines():
            event = json.loads(line)
            require(event["event"] == "focused-workspace-changed", "unexpected event type")
            actual.append((event["prevWorkspace"], event["workspace"]))
        return actual == expected

    def restored():
        # The running daemon may publish an empty snapshot. Shutdown must remove it.
        try:
            if json.loads(s.wal.read_text())["entries"] != []:
                return False
        except FileNotFoundError:
            pass
        return (s.frames == original and len(s.keys) == 1 and delivered()
                and s.cli("list-workspaces", "--focused", "--format", "%{workspace}") == "1"
                and s.cli("list-windows", "--focused", "--format",
                          "%{window-id-native}") == str(s.keys[0]))

    wait("initial workspace subscription", delivered, s.children)
    for batch in range(1, 21):
        for _ in range(25):
            s.cli("workspace", "2")
            s.cli("workspace", "1")
            expected.extend([("1", "2"), ("2", "1")])
        s.observe(f"burst {batch} frames, focus, events and journal", restored)
        s.parking()
        require(s.cli("list-workspaces", "--focused", "--format", "%{workspace}") == "2",
                "wrong parked workspace")
        s.cli("workspace", "1")
        expected.extend([("1", "2"), ("2", "1")])
        s.observe(f"park round trip {batch}", restored)
        s.configuration()
        s.observe(f"reload round trip {batch}", restored)
        require(daemon.peer() == daemon.pid, "server changed during stress")


def main(work, binary, fixture):
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    session = Session(work, binary, fixture)
    try:
        session.start()
        stress(session)
    finally:
        session.shutdown()


if __name__ == "__main__":
    main(*(Path(arg).resolve() for arg in sys.argv[1:]))
