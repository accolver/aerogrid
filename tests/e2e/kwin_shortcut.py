"""Real KGlobalAccel service dispatch, not key recognition or a latency sample."""

import json
import os
from pathlib import Path
import re
import subprocess


def call(dest, path, method, *args):
    return subprocess.check_output(
        ["gdbus", "call", "--address", os.environ["DBUS_SESSION_BUS_ADDRESS"],
         "--dest", dest, "--object-path", path, "--method", method, *args],
        text=True, timeout=3).strip()


def private_owner(work):
    pid = int(os.environ["AEROGRID_SHELL_PID"])
    proc = Path(f"/proc/{pid}")
    argv = (proc / "cmdline").read_bytes().split(b"\0")
    exe_name = (proc / "exe").resolve().name
    is_kwin = (
        exe_name == "kwin_wayland"
        or (
            exe_name == "exe"
            and (proc / "comm").read_text().strip() == "kwin_wayland"
            and bool(argv)
            and Path(os.fsdecode(argv[0])).name == "kwin_wayland"
        )
    )
    if (not work.match("/tmp/aerogrid-test.*/run") or work != Path(os.environ["XDG_RUNTIME_DIR"])
            or os.environ["WAYLAND_DISPLAY"] != "aerogrid-test"
            or os.environ["DBUS_SYSTEM_BUS_ADDRESS"] != os.environ["DBUS_SESSION_BUS_ADDRESS"]
            or not is_kwin
            or b"--virtual" not in argv
            or int((proc / "status").read_text().split("PPid:")[1].split()[0]) != os.getppid()):
        raise RuntimeError("expected sibling virtual KWin in the private runner")
    bus = "org.freedesktop.DBus"
    for service in ("org.kde.KWin", "org.kde.kglobalaccel"):
        owner = call(bus, "/org/freedesktop/DBus", bus + ".GetNameOwner", service)
        name, = re.fullmatch(r"\('(:[0-9.]+)',\)", owner).groups()
        if call(bus, "/org/freedesktop/DBus", bus + ".GetConnectionUnixProcessID",
                name) != f"(uint32 {pid},)":
            raise RuntimeError(f"{service} is not owned by the private KWin")
    return name  # Pin calls to the verified KGlobalAccel connection.


def registered(work):
    owner = private_owner(work)
    root = "org.kde.KGlobalAccel."
    reply = call(owner, "/kglobalaccel", root + "getComponent", "aerospace-rs")
    path, = re.fullmatch(r"\(objectpath '(/component/\w+)',\)", reply).groups()
    names = call(owner, path, "org.kde.kglobalaccel.Component.shortcutNames", "default")
    match = re.fullmatch(r"\(\['(_k_session:[0-9a-fA-F]{32}:\d+\.\d+:mode-main-id-\d+)'\],\)", names)
    if not match:
        return None
    action = match[1]
    keys = call(owner, "/kglobalaccel", root + "shortcutKeys",
                str(["aerospace-rs", action, "AeroGrid", "AeroGrid [main] ctrl-alt-shift-9"]))
    # Replay publishes the action via doRegister before setShortcutKeys.
    if keys == "(@a(ai) [],)":
        return None
    combo = 0x04000000 | 0x08000000 | 0x02000000 | ord("9")
    if keys != f"([([{combo}, 0, 0, 0],)],)":
        raise RuntimeError(f"unexpected Ctrl+Alt+Shift+9 registration: {keys}")
    return owner, path, action


def invoke(owner, path, action):
    if call(owner, path, "org.kde.kglobalaccel.Component.invokeShortcut", action, "default") != "()":
        raise RuntimeError("unexpected invokeShortcut reply")


def replacement_wal(journal, daemon_pid, fixture_pid, handles):
    entries = journal["entries"]
    return (type(journal["daemon_pid"]) is int and journal["daemon_pid"] == daemon_pid
            and len(handles) == 2 and len(entries) == 2
            and all(type(e["handle"]) is int and type(e["pid"]) is int
                    and e["pid"] == fixture_pid and e["hide_method"] == "WaylandMinimize"
                    for e in entries)
            and {e["handle"] for e in entries} == handles)


def crash_recovery(work, manager, args, wait, children, connected, query, snapshot,
                   cli, before, adopted, fixture_pid):
    owner, _, action = registered(work)
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("expected SIGKILL")
    children.remove(manager)

    def released():
        if private_owner(work) != owner:
            raise RuntimeError("private KGlobalAccel owner changed")
        return call(owner, "/kglobalaccel", "org.kde.KGlobalAccel.shortcutKeys",
                    str(["aerospace-rs", action, "AeroGrid", "AeroGrid [main] ctrl-alt-shift-9"])) == "(@a(ai) [],)"

    wait("SIGKILL released Ctrl+Alt+Shift+9 before restart", released, children, 12)
    originals = {w["id"]: (w["frame"], w["flags"]) for w in before["windows"]}

    def visible(data):
        return (data and data["instance"] == before["instance"] and len(data["windows"]) == 2
                and {w["id"] for w in data["windows"]} == originals.keys()
                and all(not w["minimized"] and (w["frame"], w["flags"]) == originals[w["id"]]
                        for w in data["windows"]) and data)

    wait("both clients restored after daemon death", lambda: visible(snapshot()), children)
    replacement = subprocess.Popen(args)
    children.append(replacement)
    wait("replacement daemon connected", connected, children)
    query("workspace", "1")
    target = wait("replacement registered Ctrl+Alt+Shift+9", lambda: registered(work), children)
    if target[2] == action:
        raise RuntimeError("replacement reused the crashed connection's action")
    if query("list-workspaces", "--focused", "--format", "%{workspace}") != "1":
        raise RuntimeError("replacement did not start on workspace 1")
    # The replacement backend can allocate different opaque handles for the same UUIDs.
    def readopted():
        data = visible(adopted())
        return data if data and sum(w["focused"] for w in data["windows"]) == 1 else None

    shown = wait("replacement exact visible frames, handles and focus", readopted, children)
    handles = {w["handle"] for w in shown["windows"]}
    events = work / "replacement.jsonl"
    with events.open("w") as out:
        children.append(subprocess.Popen([cli, "subscribe", "focused-workspace-changed",
                                          "binding-triggered"], stdout=out))
    wait("replacement subscription", lambda: any(json.loads(line).get("workspace") == "1"
         for line in events.read_bytes().splitlines()), children)
    offset = events.stat().st_size
    invoke(*target)

    def dispatched():
        data = snapshot()
        journal = json.loads((work / "recovery.json").read_bytes())
        return ([json.loads(line) for line in events.read_bytes()[offset:].splitlines()] == [
            {"event": "binding-triggered", "mode": "main", "binding": "alt-ctrl-shift-9"},
            {"event": "focused-workspace-changed", "prevWorkspace": "1", "workspace": "2"},
        ] and data and data["instance"] == shown["instance"] and data["seq"] > shown["seq"]
            and {w["id"] for w in data["windows"]} == originals.keys()
            and len(data["windows"]) == 2 and all(w["minimized"] and not w["focused"]
                and w["flags"] == [True] * 3 and w["frame"] == originals[w["id"]][0]
                for w in data["windows"])
            and replacement_wal(journal, replacement.pid, fixture_pid, handles)
            and query("list-workspaces", "--focused", "--format", "%{workspace}") == "2")

    wait("replacement shortcut events, native hide and WAL", dispatched, children)
