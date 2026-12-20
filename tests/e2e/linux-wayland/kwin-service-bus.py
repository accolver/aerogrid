"""Run with dbus-run-session -- /usr/bin/python3 -B tests/e2e/linux-wayland/kwin-service-bus.py."""
import os
from pathlib import Path
import sys

from gi.repository import Gio, GLib

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from kwin_service import APP, BUS, BUS_PATH, COMPONENT, SERVICES, Service


def name(method, target):
    args = GLib.Variant("(s)", (target,)) if method == "ReleaseName" else GLib.Variant("(su)", (target, 4))
    reply = owner.call_sync(BUS, BUS_PATH, BUS, method, args, None, Gio.DBusCallFlags.NO_AUTO_START, 2000, None)
    assert reply.unpack() == (1,)


def monitor():
    service = Service.__new__(Service)
    service.pid = os.getpid()
    service.connect()
    service.fence()
    return service


if not __debug__:
    raise RuntimeError("bus assertions require Python without optimization")
if Path(f"/proc/{os.getppid()}/exe").resolve().name != "dbus-run-session":
    raise RuntimeError("private dbus-run-session required")
owner = Gio.DBusConnection.new_for_address_sync(
    os.environ["DBUS_SESSION_BUS_ADDRESS"],
    Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
    None, None)
for service_name in SERVICES:
    name("RequestName", service_name)

for service_name in SERVICES:
    watched = monitor()
    name("ReleaseName", service_name)
    name("RequestName", service_name)
    assert watched.resolve() == watched.owners
    # A round trip on the observing connection orders all previous deliveries.
    # Do not pump the default context: the runner may be busy sampling idle CPU.
    assert watched.signals.failed, "transient owner loss queued instead of latched"

press = monitor()
path = "/component/aerospace_rs"
action = "mode-main-id-2"
press.signals.expected = owner.get_unique_name(), path, COMPONENT, "globalShortcutPressed", APP, action
for i in range(2):
    owner.emit_signal(None, path, COMPONENT, "globalShortcutPressed", GLib.Variant("(ssx)", (APP, action, 0)))
    owner.call_sync(BUS, BUS_PATH, BUS, "GetId", None, None, Gio.DBusCallFlags.NONE, 2000, None)
    assert press.resolve() == press.owners
    assert press.signals.count == i + 1 and press.signals.failed == bool(i)
print("PASS: continuous private owner loss/reacquisition and duplicate presses")
