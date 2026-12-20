"""Failure-only evidence for the private two-window KWin lifecycle."""

import json
import os
import re
import select
import subprocess
import time
import uuid


LIMIT = 64 * 1024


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


def inspect(cli, *args):
    # Bound both bytes and elapsed time, even for a child that never closes stdout.
    with subprocess.Popen([cli, *args], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
        deadline = time.monotonic() + 1
        raw = bytearray()
        try:
            while True:
                left = deadline - time.monotonic()
                if left <= 0 or not select.select([child.stdout], [], [], left)[0]:
                    raise TimeoutError
                chunk = os.read(child.stdout.fileno(), LIMIT + 1 - len(raw))
                if not chunk:
                    break
                raw.extend(chunk)
                if len(raw) > LIMIT:
                    raise ValueError("oversize CLI response")
            if child.wait(timeout=max(0, deadline - time.monotonic())):
                raise subprocess.CalledProcessError(child.returncode, args)
            return raw.decode().strip()
        finally:
            if child.poll() is None:
                child.kill()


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


def save_kwin_failure(work, cli, fixture_pid, daemon_pid, checkpoints, last_probe=None):
    def sample(name, read, observed=None):
        try:
            return read(read_sample(work / name) if name else observed)
        except FileNotFoundError:
            return "missing"
        except (KeyError, TypeError, ValueError, AttributeError, OverflowError, RecursionError, OSError):
            return "unreadable"

    adopted = sample("before.json", lambda data: {
        kwin_id(w["id"]): int(w["handle"]) for w in data["windows"] if w["pid"] == fixture_pid
    })
    handles = adopted if isinstance(adopted, dict) else {}

    def native(data):
        windows = []
        for w in data["windows"]:
            if w["pid"] != fixture_pid:
                continue
            ident = kwin_id(w["id"])
            if (len(w["frame"]) != 4 or len(windows) >= 2 or len(w["flags"]) != 3
                    or any(type(flag) is not bool for flag in [*w["flags"], w["focused"], w["minimized"]])):
                raise ValueError("unexpected fixture report")
            windows.append(dict(id=ident, handle=handles.get(ident), frame=list(map(int, w["frame"])),
                                minimized=w["minimized"], focused=w["focused"], flags=w["flags"]))
        return {"seq": int(data["seq"]), "windows": windows}

    def journal(data):
        # The assertion already decoded the retained probe. Cap that projection
        # independently of the file read limit, including on unexpected clients.
        entries = data["entries"]
        return {
            "wal_seq": int(data["wal_seq"]), "same_daemon": data["daemon_pid"] == daemon_pid,
            "total_entries": len(entries),
            "entries": "oversize" if len(entries) > 16 else [
                {"handle": int(e["handle"]), "wayland_minimize": e["hide_method"] == "WaylandMinimize"}
                for e in entries if e["pid"] == fixture_pid
            ],
        }

    def capture():
        return {"native": sample("shell.log", native),
                "journal": sample("recovery.json", journal)}

    def publish():
        tmp = work / "failure.tmp"
        tmp.write_text(json.dumps(evidence))
        tmp.replace(work / "failure.json")

    # Even a read-only CLI request can trigger a new layout transaction.
    evidence = {key: int(value) for key, value in checkpoints.items()}
    if last_probe is not None:
        data, wal = last_probe
        evidence["last_rehide_probe"] = {
            "native": sample(None, native, data) if data else "incomplete",
            "journal": sample(None, journal, wal) if wal else "incomplete",
        }
    evidence.update(capture())
    publish()
    if "reload_1_parked_seq" in checkpoints and "reload_2_rehidden_seq" not in checkpoints:
        evidence["scripts_after_failure"] = script_status(work)
        publish()
    try:
        rows = inspect(cli, "list-windows", "--monitor", "all", "--pid", str(fixture_pid), "--format",
                       "%{window-id-native}|%{workspace}|%{window-layout}")
        layouts = {"h_tiles", "v_tiles", "h_accordion", "v_accordion", "floating",
                   "fullscreen", "minimized", "hidden", "popup"}
        evidence["logical"] = [
            {"id": int(handle), "workspace": ws if ws in ("1", "2") else "other",
             "layout": layout if layout in layouts else "other"}
            for handle, ws, layout in (row.split("|") for row in rows.splitlines())
        ]
        focused = inspect(cli, "list-workspaces", "--focused", "--format", "%{workspace}")
        evidence["focused_workspace"] = focused if focused in ("1", "2") else "other"
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        evidence["cli_error"] = type(error).__name__
    evidence["after_queries"] = capture()
    publish()
