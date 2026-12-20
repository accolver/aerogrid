"""Real KGlobalAccel service dispatch, not key recognition or a latency sample."""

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
    if (not work.match("/tmp/aerogrid-test.*/run") or work != Path(os.environ["XDG_RUNTIME_DIR"])
            or os.environ["WAYLAND_DISPLAY"] != "aerogrid-test"
            or os.environ["DBUS_SYSTEM_BUS_ADDRESS"] != os.environ["DBUS_SESSION_BUS_ADDRESS"]
            or (proc / "exe").resolve().name != "kwin_wayland"
            or b"--virtual" not in (proc / "cmdline").read_bytes().split(b"\0")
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
    match = re.fullmatch(r"\(\['(mode-main-id-\d+)'\],\)", names)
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
