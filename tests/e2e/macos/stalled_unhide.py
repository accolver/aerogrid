"""Keep a stopped client's recovery records while a responsive client returns."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

from daily import Session, cancel, foreground, require, wait


def damaged_copies(s, raw):
    changed = json.loads(raw)
    changed["wal_seq"] += 1
    for name, damaged, reason in (
        ("truncated", raw[:len(raw) // 2], "JSON serialization/parse error:"),
        ("checksum", json.dumps(changed).encode(), "BLAKE3 checksum mismatch"),
    ):
        foreground()
        copy = s.work / f"{name}.wal"
        status = s.work / f"{name}.json"
        copy.write_bytes(damaged)
        # Verification must fail before acquiring the live daemon's socket lock.
        subprocess.run(["/usr/bin/open", "-g", "-n", s.binary.parents[1], "--args",
                        "--recover-only", "--socket", os.environ["AEROSPACE_SOCKET"],
                        "--wal-path", copy, "--status-file", status], check=True, timeout=5)
        wait(f"{name} recovery status", status.exists, s.children, 5)
        report = json.loads(status.read_bytes())
        require(not report["ok"] and report["exit_code"] == 2 and report["wal_seq"] is None
                and report["message"].startswith("WAL verification failed: WAL " + reason)
                and all(report[k] == 0 for k in
                        ("restored", "failed", "skipped_visible", "skipped_stale_pid"))
                and copy.read_bytes() == damaged and s.wal.read_bytes() == raw,
                f"{name} copy was not rejected intact")


def trial(s):
    s.start()
    manager, stalled = s.children
    control = s.add_pair()
    s.tiles(4, 1)
    before = s.frames.copy()
    s.parking()
    parked = s.frames.copy()
    raw = s.wal.read_bytes()
    doc = json.loads(raw)
    require(doc["daemon_pid"] == manager.pid and len(doc["entries"]) == 4
            and {e["handle"] for e in doc["entries"]} == before.keys(), "wrong parking journal")
    for entry in doc["entries"]:
        n = entry["handle"]
        require(s.records[n]["pid"] == entry["pid"] and entry["hide_method"] == "CornerPark"
                and [entry["restore_rect"][k] for k in ("x", "y", "width", "height")] == before[n],
                "wrong fixture identity or restore frame")
    damaged_copies(s, raw)
    s.observe("all four remain parked", lambda: s.frames == parked and s.wal.read_bytes() == raw)
    pending = {e["handle"]: e for e in doc["entries"] if e["pid"] == stalled.pid}
    visible = {n: frame for n, frame in before.items() if n not in pending}
    require(len(pending) == 2, "expected two stopped windows")

    last_seq = json.loads(s.reports[control].read_bytes())["seq"]

    def returned():
        nonlocal last_seq
        foreground()
        # Session.observe needs a fresh report from every process. Only the
        # responsive fixture can publish while its sibling is stopped.
        data = json.loads(s.reports[control].read_bytes())
        frames = {w["id"]: w["frame"] for w in data["windows"]
                  if w["pid"] == control.pid and not w["minimized"]}
        # desktop.wait retries missing files and JSON decode failures. Once
        # parked, every sampled journal must remain readable and complete.
        try:
            journal = s.wal.read_bytes()
            current = json.loads(journal)
        except (OSError, json.JSONDecodeError) as error:
            raise AssertionError("lost journal during return") from error
        live = {e["handle"]: e for e in current["entries"]}
        require(all(live.get(n) == e for n, e in pending.items()), "lost a stopped window")
        if data["seq"] <= last_seq:
            return False
        last_seq = data["seq"]
        return (frames == visible and current["daemon_pid"] == manager.pid
                and len(current["entries"]) == 2
                and live == pending and journal)

    def stopped():
        state = subprocess.check_output(["ps", "-o", "state=", "-p", str(stalled.pid)],
                                        text=True, timeout=2)
        return state.strip().startswith("T")

    foreground()
    try:
        stalled.send_signal(signal.SIGSTOP)
        wait("fixture stopped", stopped, s.children, 2)
        s.cli("workspace", "1")
        require(s.cli("list-workspaces", "--focused", "--format", "%{workspace}") == "1",
                "return did not commit")
        journal = wait("only stopped pair remains journaled", returned, s.children, 5)
        watchdog = subprocess.check_output(
            ["pgrep", "-P", str(manager.pid), "-f", "/aerospaced-watchdog"], timeout=3)
        fresh = wait("fresh control frames before crash", returned, s.children, 2)
        require(len(watchdog.split()) == 1 and manager.peer() == manager.pid and stopped()
                and fresh == journal == s.wal.read_bytes(), "lost pre-crash evidence")
        foreground()
        manager.kill()
        require(manager.wait(5) == -signal.SIGKILL, "wrong exit status")
        s.children.remove(manager)
        require(s.wal.read_bytes() == journal, "lost stopped pair during crash")
    finally:
        stalled.send_signal(signal.SIGCONT)
    s.observe("exact restoration of both pairs", lambda: s.frames == before and not s.wal.exists())


if __name__ == "__main__":
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, cancel)
    session = Session(*(Path(arg).resolve() for arg in sys.argv[1:]))
    try:
        trial(session)
    finally:
        session.shutdown()
