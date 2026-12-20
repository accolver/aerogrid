"""Failure-only evidence for private KWin lifecycle and workload runs."""

import json
import os
import re
import subprocess
import uuid

from wayland_failure import LIMIT, checkpoint_summary, inspect, logical_summary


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


def script_status(work):
    """Query only the private runner's KWin, even if the well-known name changes."""
    status = {"ag-observer": "unavailable", "aerospace-rs": "unavailable"}
    address = os.environ.get("DBUS_SESSION_BUS_ADDRESS")
    if (not address or not work.match("/tmp/aerogrid-test.*/run")
            or str(work) != os.environ.get("XDG_RUNTIME_DIR")
            or os.environ.get("WAYLAND_DISPLAY") != "aerogrid-test"):
        return status

    def call(dest, path, method, arg):
        return inspect("gdbus", "call", "--address", address, "--dest", dest,
                       "--object-path", path, "--method", method, arg)

    bus = "org.freedesktop.DBus"
    path = "/org/freedesktop/DBus"
    try:
        pid = int(os.environ["AEROGRID_SHELL_PID"])
        owner = re.fullmatch(r"\('(:[0-9]+\.[0-9]+)',\)",
                             call(bus, path, bus + ".GetNameOwner", "org.kde.KWin"))
        if not owner or call(bus, path, bus + ".GetConnectionUnixProcessID",
                             owner[1]) != f"(uint32 {pid},)":
            return status
    except (KeyError, ValueError, OSError, subprocess.SubprocessError):
        return status
    for name in status:
        try:
            reply = call(owner[1], "/Scripting", "org.kde.kwin.Scripting.isScriptLoaded", name)
            status[name] = {"(true,)": True, "(false,)": False}[reply]
        except (KeyError, ValueError, OSError, subprocess.SubprocessError):
            pass
    return status


def kwin_wal_snapshot(cli, daemon_pid):
    """Accept only the complete, bounded diagnostic schema for this daemon."""
    if daemon_pid is None:
        return "unavailable"
    try:
        raw = inspect(cli, "debug-windows")
    except (OSError, subprocess.SubprocessError):
        return "unavailable"
    except ValueError:
        return "unreadable"
    if raw == "busy":
        return raw

    def unique(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError("duplicate field")
        return obj

    def u64(value):
        return type(value) is int and 0 <= value < 2**64

    def record(obj, counters, optional, flags, other):
        return (isinstance(obj, dict) and obj.keys() == set(counters + optional + flags + other)
                and all(u64(obj[k]) for k in counters)
                and all(obj[k] is None or u64(obj[k]) for k in optional)
                and all(obj[k] is None or type(obj[k]) is bool for k in flags))

    def target(t):
        return (record(t, ("handle", "tx_gen"), ("superseded_us", "retired_us", "receipt_us", "batch"),
                       (), ("inserted", "receipt"))
                and type(t["inserted"]) is bool
                and t["receipt"] in (None, "hidden", "gone", "ambiguous"))

    def delivery(d):
        return (record(d, ("epoch", "total", "replays"),
                       ("dispatch_epoch", "translated", "queued_us", "seq", "poll", "offered_us",
                        "ack_us", "evicted_us"), (), ("targets",))
                and isinstance(d["targets"], list) and len(d["targets"]) <= 8
                and all(target(t) for t in d["targets"]))

    def attempt(a):
        return (record(a, ("plan", "wal_seq", "submitted_us"),
                       ("worker_us", "locked_us", "rename_us", "renamed_us", "returned_us",
                        "wait_us", "verdict_us", "stage_us", "dispatch_us", "dispatch_return_us"),
                       ("published", "current", "authorized", "current_on_return"),
                       ("writer", "verdict", "delivery"))
                and a["writer"] in (None, "ok", "cancelled", "prepare_error", "write_error")
                and a["verdict"] in (None, "ack", "deadline", "superseded", "write_error", "join_error")
                and delivery(a["delivery"]))

    try:
        data = json.loads(raw, object_pairs_hook=unique)
    except (ValueError, RecursionError):
        return "unreadable"
    if (isinstance(data, dict) and data.keys() == {"pid", "evicted", "attempts"}
            and type(data["pid"]) is int and 0 < data["pid"] < 2**32 and data["pid"] == daemon_pid
            and type(data["evicted"]) is bool and isinstance(data["attempts"], list)
            and len(data["attempts"]) <= 6 and all(attempt(a) for a in data["attempts"])):
        return data
    return "unreadable"


def save_kwin_failure(work, cli, fixture_pid, daemon_pid, checkpoints, last_probe=None,
                      *, last_soak_native=None):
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
    if last_soak_native is not None:
        evidence["last_soak_native"] = sample(None, native, last_soak_native)
    if last_probe is not None:
        data, wal = last_probe
        evidence["last_rehide_probe"] = {
            "native": sample(None, native, data) if data else "incomplete",
            "journal": sample(None, journal, wal) if wal else "incomplete",
        }
    evidence.update(capture())
    publish()
    if os.getenv("AEROGRID_KWIN_WAL_TIMINGS") == "1":
        evidence["kwin_wal"] = kwin_wal_snapshot(cli, daemon_pid)
        publish()
    if "reload_1_parked_seq" in checkpoints and "reload_2_rehidden_seq" not in checkpoints:
        evidence["scripts_after_failure"] = script_status(work)
        publish()
    if daemon_pid is None:
        return
    logical_summary(evidence, cli, fixture_pid)
    evidence["after_queries"] = capture()
    publish()
