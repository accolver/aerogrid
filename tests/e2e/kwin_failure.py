"""Failure-only evidence for private KWin lifecycle and workload runs."""

import json
import os
import uuid

from wayland_failure import LIMIT, checkpoint_summary, logical_summary


def read_sample(path):
    with path.open("rb") as stream:
        if path.name == "shell.log":
            # KWin logs continuously. Never interpret a partially written line.
            start = max(0, os.fstat(stream.fileno()).st_size - LIMIT)
            stream.seek(start)
            lines = stream.read(LIMIT).split(b"\n")[int(start > 0):-1]
            for line in reversed(lines):
                if line.startswith(b"qml: AG-FRAMES:"):
                    return json.loads(line.removeprefix(b"qml: AG-FRAMES:"))
            raise ValueError("no complete observation")
        raw = stream.read(LIMIT + 1)
        if len(raw) > LIMIT:
            raise ValueError("oversize sample")
        return json.loads(raw)


def kwin_id(value):
    return "{" + str(uuid.UUID(value)) + "}"


def save_kwin_failure(work, cli, fixture_pid, daemon_pid, checkpoints, last_probe=None):
    loaded = isinstance(fixture_pid, set)
    pids = fixture_pid if loaded else {fixture_pid}
    window_limit = 50 if loaded else 2
    entry_limit = 100 if loaded else 16

    def sample(name, read, observed=None):
        try:
            return read(read_sample(work / name) if name else observed)
        except FileNotFoundError:
            return "missing"
        except (KeyError, TypeError, ValueError, AttributeError, OverflowError, RecursionError, OSError):
            return "unreadable"

    adopted = sample("before.json", lambda data: {
        kwin_id(w["id"]): int(w["handle"]) for w in data["windows"] if w["pid"] in pids
    })
    handles = adopted if isinstance(adopted, dict) else {}

    def native(data):
        windows = []
        total = 0
        for w in data["windows"]:
            if w["pid"] not in pids:
                continue
            total += 1
            if total > window_limit:
                continue
            ident = kwin_id(w["id"])
            if (len(w["frame"]) != 4 or len(w["flags"]) != 3
                    or any(type(flag) is not bool for flag in [*w["flags"], w["focused"], w["minimized"]])):
                raise ValueError("unexpected fixture report")
            windows.append(dict(id=ident, handle=handles.get(ident), frame=list(map(int, w["frame"])),
                                minimized=w["minimized"], focused=w["focused"], flags=w["flags"]))
        if total > window_limit:
            return {"seq": int(data["seq"]), "total_windows": total, "windows": "oversize"}
        return {"seq": int(data["seq"]), "windows": windows}

    def journal(data):
        # The assertion already decoded the retained probe. Cap that projection
        # independently of the file read limit, including on unexpected clients.
        entries = data["entries"]
        return {
            "wal_seq": int(data["wal_seq"]),
            "same_daemon": daemon_pid is not None and data["daemon_pid"] == daemon_pid,
            "total_entries": len(entries),
            "entries": "oversize" if len(entries) > entry_limit else [
                {"handle": int(e["handle"]), "wayland_minimize": e["hide_method"] == "WaylandMinimize"}
                for e in entries if e["pid"] in pids
            ],
        }

    def capture():
        return {"native": sample("shell.log", native),
                "journal": sample("recovery.json", journal)}

    def publish():
        tmp = work / "failure.tmp"
        tmp.write_text(json.dumps(evidence, allow_nan=False))
        tmp.replace(work / "failure.json")

    # Even a read-only CLI request can trigger a new layout transaction.
    evidence = checkpoint_summary(checkpoints)
    if last_probe is not None:
        data, wal = last_probe
        evidence["last_rehide_probe"] = {
            "native": sample(None, native, data) if data else "incomplete",
            "journal": sample(None, journal, wal) if wal else "incomplete",
        }
    evidence.update(capture())
    publish()
    if daemon_pid is None:
        return
    logical_summary(evidence, cli, fixture_pid)
    evidence["after_queries"] = capture()
    publish()
