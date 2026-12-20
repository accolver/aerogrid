"""#35: SIGKILL after Mutter unminimizes, inside the daemon's prune rename."""

import json
from pathlib import Path
import re
import stat


def check_candidate(old, new):
    if (old["schema_version"] != 1 or new["wal_seq"] <= old["wal_seq"]
            or new["updated_at_ms"] < old["updated_at_ms"]
            or not re.fullmatch("[0-9a-f]{64}", new["blake3_hex"])
            or new["blake3_hex"] == old["blake3_hex"]
            or new != dict(old, entries=[], wal_seq=new["wal_seq"],
                           updated_at_ms=new["updated_at_ms"], blake3_hex=new["blake3_hex"])):
        raise RuntimeError("expected a newer prune of exactly the owned hide")


def evidence(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600:
        raise RuntimeError("expected private regular WAL file")
    return info.st_dev, info.st_ino, path.read_bytes()


def interrupt_prune(initial, entries, manager, wal, sample, query, wait, children):
    work = wal.parent
    original = evidence(wal)
    old = json.loads(original[2])
    if (old["daemon_pid"] != manager.pid or old["entries"] != entries
            or initial["midShow"]["restores"] != 0):
        raise RuntimeError("parked journal changed before arming")
    (work / "prune.arm").touch(exist_ok=False)
    query("enable", "off")

    def boundary():
        marker = (work / "prune.cut").read_text()
        if marker.endswith("\n") and marker.count("\n") == 2:
            timestamp, source = marker.splitlines()
            return int(timestamp), Path(source)

    rename_us, path = wait("daemon entered WAL rename", boundary, children)
    if path.parent != work or not re.fullmatch(rf"\.recovery\.json\.tmp\.{manager.pid}\.\d+", path.name):
        raise RuntimeError("wrong rename source")
    candidate = evidence(path)
    new = json.loads(candidate[2])
    check_candidate(old, new)

    def unchanged():
        if (list(work.glob(".recovery.json.tmp.*")) != [path]
                or evidence(wal) != original or evidence(path) != candidate):
            raise RuntimeError("original WAL or blocked candidate changed")

    def shown():
        data = sample()
        cut = data["midShow"]
        if cut["nowUs"] <= rename_us:
            return None
        if (not cut["connected"] or not cut.get("shownUs") or cut["shownUs"] >= rename_us
                or cut["show"] <= cut["hide"] or cut["owned"] or cut["restores"] != 1
                or data["windows"][0]["minimized"] or data["windows"][0]["changes"]
                != initial["windows"][0]["changes"] + 1):
            raise RuntimeError(f"missing unique native show before prune: {data}")
        return data

    live = wait("visible, released target and untouched control at rename", shown, children)
    unchanged()
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("expected daemon SIGKILL")
    children.remove(manager)
    unchanged()

    def disconnected():
        data = sample()
        cut = data["midShow"]
        if (data["windows"][0]["changes"] != live["windows"][0]["changes"]
                or data["windows"][0]["minimized"] or cut["owned"] or cut["restores"] != 1
                or cut["show"] != live["midShow"]["show"] or cut["armedUs"] is not None
                or cut["firedUs"] is not None or cut["timerRestored"] is not None):
            raise RuntimeError(f"unexpected recovery of visible window: {data}")
        if data["seq"] > live["seq"] and cut["disconnected"] and cut.get("cleanDisconnect"):
            return data

    offline = wait("disconnect without owners or grabs", disconnected, children, 3)
    start = offline["midShow"]["nowUs"]

    def grace():
        data = disconnected()
        if not data or data["midShow"]["offlineUs"] != offline["midShow"]["offlineUs"]:
            raise RuntimeError("lost original disconnected stream")
        if data["seq"] > offline["seq"] and data["midShow"]["nowUs"] - start >= 3_000_000:
            return data

    final = wait("both windows unchanged through disconnect grace", grace, children, 7)
    unchanged()
    print("Pre-rename SIGKILL:", json.dumps({
        "wal_seq": old["wal_seq"], "candidate_seq": new["wal_seq"],
        "candidate_entries": len(new["entries"]), "retained_handle": entries[0]["handle"],
        "hide": live["midShow"]["hide"], "show": live["midShow"]["show"],
        "show_to_rename_us": rename_us - live["midShow"]["shownUs"],
        "restores": final["midShow"]["restores"], "grace_us": final["midShow"]["nowUs"] - start,
        "seq": [d["seq"] for d in (initial, live, offline, final)],
        "control_changes": final["windows"][1]["changes"] - initial["windows"][1]["changes"],
        "frames": [w["frame"] for w in final["windows"]],
    }), flush=True)
