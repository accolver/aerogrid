"""Private KGlobalAccel registered-action workload. No key injection or service clock."""

import json
import math
import os
from pathlib import Path
import re
import time

from loaded_timings import unique
from wayland_budgets import _check_original_identities, verify_private_loaded_session


BUS = "org.freedesktop.DBus"
BUS_PATH = "/org/freedesktop/DBus"
SERVICES = ("org.kde.KWin", "org.kde.kglobalaccel")
COMPONENT = "org.kde.kglobalaccel.Component"
APP = "aerogrid"
KEYS = {digit: [0x08000000 | ord(digit), 0, 0, 0] for digit in "21"}


def is_kwin_wayland_proc(proc, argv, *, readlink=os.readlink):
    try:
        exe = Path(readlink(proc / "exe"))
    except PermissionError:
        # Distros that grant cap_sys_nice=ep to kwin_wayland set PR_SET_DUMPABLE=0,
        # which makes /proc/<pid>/exe unreadable to unprivileged sibling processes.
        try:
            comm = (proc / "comm").read_bytes().strip()
        except OSError:
            return False
        return (
            comm == b"kwin_wayland"
            and bool(argv)
            and Path(os.fsdecode(argv[0])).name == "kwin_wayland"
        )
    except OSError:
        return False
    try:
        return (proc / exe).resolve().name == "kwin_wayland"
    except OSError:
        return False


def private_kwin(work, pid):
    verify_private_loaded_session(work, pid, os.environ, "AEROGRID_KWIN_LOADED_SERVICE")
    if (any(key in os.environ for key in ("KDE_FULL_SESSION", "KDE_SESSION_VERSION",
                                          "KDE_SESSION_UID", "XDG_CONFIG_DIRS"))
            or any(os.getenv("AEROGRID_" + key, "0") not in ("", "0") for key in
                   ("KWIN_SHORTCUT", "KWIN_PRIORITY", "KWIN_RELOAD", "GNOME_LOADED_CHORDS"))
            or os.getenv("XDG_CURRENT_DESKTOP") != "KDE"
            or os.getenv("AEROGRID_SOCKET") != str(work / "aerogrid/s.sock")
            or not (work / "aerogrid-test").is_socket() or (work / "aerogrid-test").is_symlink()):
        raise RuntimeError("expected isolated KWin loaded runner")

    def parent(process):
        return int((process / "status").read_text().split("PPid:")[1].split()[0])

    launcher = os.getppid()
    proc = Path(f"/proc/{pid}")
    session = Path("/proc") / str(parent(Path("/proc") / str(launcher)))
    argv = (proc / "cmdline").read_bytes().split(b"\0")
    args = argv[1:]
    if (parent(proc) != launcher or (session / "exe").resolve().name != "dbus-run-session"
            or not is_kwin_wayland_proc(proc, argv)
            or args != [b"--virtual", b"--width", b"8016", b"--height", b"800",
                        b"--no-lockscreen", b"--socket", b"aerogrid-test", b""]):
        raise RuntimeError("expected sibling private virtual KWin on the disposable bus")


class Frames:
    """A byte fence excludes even a partially written pre-return report."""

    LIMIT = 65536

    def __init__(self, path):
        self.path = path
        self.file = path.open("rb", buffering=0)
        self.end = 0
        self.tail = b""
        self.last = None
        self.original = None

    def fence(self):
        info = self.path.lstat()
        if not os.path.samestat(info, os.fstat(self.file.fileno())) or info.st_size < self.end:
            raise RuntimeError("KWin log rotated or truncated")
        self.end = info.st_size
        return self.end

    def read(self):
        end = self.fence()
        while self.file.tell() < end:
            offset = self.file.tell() - len(self.tail)
            chunk = self.file.read(min(self.LIMIT, end - self.file.tell()))
            if not chunk:
                raise RuntimeError("short KWin log read")
            lines = (self.tail + chunk).split(b"\n")
            self.tail = lines.pop()
            if len(self.tail) > self.LIMIT:
                raise RuntimeError("oversized KWin log fragment")
            for line in lines:
                start = offset
                offset += len(line) + 1
                if len(line) > self.LIMIT:
                    raise RuntimeError("oversized KWin log line")
                if b"AG-FRAMES:" not in line:
                    continue
                try:
                    data = json.loads(line.split(b"AG-FRAMES:", 1)[1], object_pairs_hook=unique)
                except ValueError as error:
                    # desktop.wait may retry JSONDecodeError; never skip a corrupt record.
                    raise RuntimeError("malformed KWin report") from error
                if (not isinstance(data, dict) or not isinstance(data.get("instance"), str)
                        or not data["instance"] or data.get("area") != [0, 0, 8016, 800]
                        or any(type(n) is not int for n in data["area"])
                        or type(data.get("screens")) is not int or data["screens"] != 1
                        or type(data.get("seq")) is not int or not isinstance(data.get("windows"), list)
                        or data["seq"] != (self.last["seq"] + 1 if self.last else 1)
                        or (self.last and data["instance"] != self.last["instance"])):
                    raise RuntimeError("invalid KWin report, gap or observer replacement")
                for w in data["windows"]:
                    if (not isinstance(w.get("id"), str) or not isinstance(w.get("title"), str)
                            or type(w.get("pid")) is not int or type(w.get("focused")) is not bool
                            or type(w.get("minimized")) is not bool or len(w["flags"]) != 3
                            or any(type(flag) is not bool for flag in w["flags"])
                            or len(w["frame"]) != 4
                            or any(
                                type(n) is not int if self.original is not None
                                else (type(n) not in (int, float) or not math.isfinite(n))
                                for n in w["frame"]
                            )):
                        raise RuntimeError("invalid KWin window report")
                if self.original:
                    _check_original_identities(data["windows"], self.original)
                self.last = data
                yield start, data

    def latest(self):
        for _ in self.read():
            pass
        return self.last


def matches(data, original, hidden):
    windows = data["windows"]
    return all(w["frame"] == original[w["id"]]["frame"] and w["minimized"] == hidden
               and w["flags"] == ([True] * 3 if hidden else original[w["id"]]["flags"])
               and w["focused"] == (not hidden and original[w["id"]]["focused"]) for w in windows)


def settle(frames, fence, original, hidden, children, probes, deadline, *, exiting=False):
    first = None
    while time.monotonic() < deadline:
        if any(child.poll() is not None for child in children):
            raise RuntimeError("lost daemon or fixture during KWin settlement")
        start = time.monotonic_ns()
        ready = False
        for offset, data in frames.read():
            match = matches(data, original, hidden)
            if offset < fence or not match:
                first = None
                ready = False
            else:
                ready = exiting or first is not None
                if first is None:
                    first = time.monotonic_ns()
        probes.append(time.monotonic_ns() - start)
        if ready and time.monotonic() < deadline:
            return first
        time.sleep(0.005)
    raise TimeoutError("KWin native settlement")


def registration(names, read_keys):
    if len(names) > 2 or len(set(names)) != len(names):
        raise RuntimeError("unexpected KWin actions")
    mapping = {}
    scope = None
    for action in names:
        match = re.fullmatch(r"(_k_session:[0-9a-fA-F]{32}:[0-9]+\.[0-9]+):mode-main-id-[0-9]+", action)
        if not match or (scope is not None and scope != match[1]):
            raise RuntimeError("unexpected KWin action name")
        scope = match[1]
        sequences = read_keys(action)
        if not sequences:  # doRegister precedes setShortcutKeys
            continue
        digit = next((d for d, key in KEYS.items() if sequences == [(key,)]), None)
        if digit is None or digit in mapping:
            raise RuntimeError("unexpected KWin shortcut keys")
        mapping[digit] = action
    return mapping if mapping.keys() == KEYS.keys() else None


def check_free(path, names, available, pinned):
    if names or available != [True, True] or (pinned and path and path != pinned[0]):
        raise RuntimeError("KWin shortcuts not free")


class Signals:
    """Sticky, constant-space observation; callbacks must not throw through Gio."""

    expected = None
    failed = False
    count = 0

    def closed(self, *_):
        self.failed = True

    def record(self, sender, path, interface, member, signature, body):
        if self.count >= 200:
            self.failed = True
            return
        self.count += 1
        if (signature != "(ssx)"
                or (sender, path, interface, member, *body[:2]) != self.expected):
            self.failed = True
        self.expected = None

    def check(self):
        if self.failed or self.expected is not None:
            raise RuntimeError("lost KWin owner or invalid shortcut delivery")


class Service:
    def __init__(self, work):
        self.work = work
        self.pid = int(os.environ["AEROGRID_SHELL_PID"])
        private_kwin(work, self.pid)
        self.frames = Frames(work / "shell.log")
        if not self.frames.latest():
            raise RuntimeError("no KWin observer")
        self.connect()

    def connect(self):
        import atexit
        from gi.repository import Gio, GLib

        self.Gio, self.GLib = Gio, GLib
        flags = Gio.DBusConnectionFlags
        self.conn = Gio.DBusConnection.new_for_address_sync(
            os.environ["DBUS_SESSION_BUS_ADDRESS"],
            flags.AUTHENTICATION_CLIENT | flags.MESSAGE_BUS_CONNECTION, None, None)
        self.signals = Signals()
        self.conn.set_exit_on_close(False)
        self.conn.connect("closed", self.signals.closed)
        # Fold signals directly on Gio's reader thread. Nothing accumulates on
        # the default context during idle or IPC, and replies fence prior input.
        token = self.conn.add_filter(self.observe)
        atexit.register(self.conn.remove_filter, token)
        for name in SERVICES:
            self.bus("AddMatch", f"type='signal',sender='{BUS}',path='{BUS_PATH}',"
                     f"interface='{BUS}',member='NameOwnerChanged',arg0='{name}'", "()")
        self.bus("AddMatch", f"type='signal',interface='{COMPONENT}',member='globalShortcutPressed'", "()")
        self.owners = self.resolve()
        self.owner = self.owners[1]
        self.pinned = None

    def observe(self, _connection, message, incoming, *_):
        if not incoming or message.get_message_type() != self.Gio.DBusMessageType.SIGNAL:
            return message
        try:
            sender, path = message.get_sender(), message.get_path()
            interface, member = message.get_interface(), message.get_member()
            if (sender, path, interface, member) == (BUS, BUS_PATH, BUS, "NameOwnerChanged"):
                self.signals.closed()
            elif (interface, member) == (COMPONENT, "globalShortcutPressed"):
                body = message.get_body()
                if body.get_type_string() != "(ssx)":
                    self.signals.closed()
                else:
                    self.signals.record(sender, path, interface, member, "(ssx)", body.unpack())
        except Exception:
            self.signals.closed()
        return None  # Private connection; no further signal consumers.

    def call(self, dest, path, interface, method, sig, args, reply):
        result = self.conn.call_sync(dest, path, interface, method, self.GLib.Variant(sig, args),
                                     self.GLib.VariantType.new(reply), self.Gio.DBusCallFlags.NO_AUTO_START,
                                     2000, None).unpack()
        return result[0] if result else None

    def bus(self, method, arg, reply):
        return self.call(BUS, BUS_PATH, BUS, method, "(s)", (arg,), reply)

    def resolve(self):
        owners = tuple(self.bus("GetNameOwner", name, "(s)") for name in SERVICES)
        if any(not name.startswith(":") or self.bus("GetConnectionUnixProcessID", name, "(u)") != self.pid
               for name in owners):
            raise RuntimeError("wrong private KWin service owner")
        return owners

    def fence(self):
        # The bus replies follow earlier signals on this same connection.
        if self.resolve() != self.owners:
            raise RuntimeError("KWin bus owners changed")
        if self.conn.is_closed():
            raise RuntimeError("KWin bus disconnected")
        self.signals.check()

    def root(self, method, sig, args, reply):
        return self.call(self.owner, "/kglobalaccel", "org.kde.KGlobalAccel", method, sig, args, reply)

    def lookup(self):
        try:
            path = self.root("getComponent", "(s)", (APP,), "(o)")
        except self.GLib.Error as error:
            if self.Gio.DBusError.get_remote_error(error) != "org.kde.kglobalaccel.NoSuchComponent":
                raise
            return None, []
        return path, self.call(self.owner, path, COMPONENT, "shortcutNames", "(s)", ("default",), "(as)")

    def availability(self):
        return [self.root("globalShortcutAvailable", "((ai)s)", ((key,), ""), "(b)")
                for key in KEYS.values()]

    def free(self):
        private_kwin(self.work, self.pid)
        path, names = self.lookup()
        check_free(path, names, self.availability(), self.pinned)
        self.fence()

    def registered(self):
        private_kwin(self.work, self.pid)
        path, names = self.lookup()
        mapping = registration(names, lambda action: self.root(
            "shortcutKeys", "(as)", ([APP, action, "AeroGrid", ""],), "(a(ai))"))
        ready = mapping and not any(self.availability())
        self.fence()
        if self.pinned and (not ready or self.pinned != (path, mapping)):
            raise RuntimeError("KWin registration changed")
        if ready:
            self.pinned = path, mapping
            return True
        return False

    def invoke(self, digit, original, children):
        self.registered()
        if any(child.poll() is not None for child in children) or not matches(
                self.frames.latest(), original, digit == "1"):
            raise RuntimeError("unexpected source state before KWin invocation")
        path, mapping = self.pinned
        action = mapping[digit]
        self.signals.expected = self.owner, path, COMPONENT, "globalShortcutPressed", APP, action
        start = time.monotonic_ns()
        self.call(self.owner, path, COMPONENT, "invokeShortcut", "(ss)", (action, "default"), "()")
        offset = self.frames.fence()
        deadline = time.monotonic() + 5
        # The callback can arrive on either side of the reply. The next
        # registered() fence after native settlement requires exactly one.
        return start, offset, deadline

    def restored(self, original, clients, probes):
        offset = self.frames.fence()
        deadline = time.monotonic() + 5
        self.free()
        settle(self.frames, offset, original, False, clients, probes, deadline, exiting=True)
        self.free()
        if (self.signals.count != 200 or os.path.lexists(self.work / "recovery.json")
                or time.monotonic() >= deadline or any(client.poll() is not None for client in clients)):
            raise RuntimeError("incomplete KWin shutdown")
