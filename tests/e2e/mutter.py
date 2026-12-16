"""Temporary output changes on the private headless Mutter instance only."""

from gi.repository import Gio, GLib


class VirtualOutputs:
    def __init__(self, shell_pid):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.owner = self.call("org.freedesktop.DBus", "/org/freedesktop/DBus",
                               "org.freedesktop.DBus", "GetNameOwner",
                               GLib.Variant("(s)", ("org.gnome.Mutter.DisplayConfig",)))[0]
        pid, = self.call("org.freedesktop.DBus", "/org/freedesktop/DBus",
                         "org.freedesktop.DBus", "GetConnectionUnixProcessID",
                         GLib.Variant("(s)", (self.owner,)))
        if pid != shell_pid:
            raise RuntimeError("display service is not the private Shell")

    def call(self, name, path, interface, method, args):
        return self.bus.call_sync(name, path, interface, method, args, None,
                                  Gio.DBusCallFlags.NONE, 5000, None).unpack()

    def display(self, method, args=None):
        return self.call(self.owner, "/org/gnome/Mutter/DisplayConfig",
                         "org.gnome.Mutter.DisplayConfig", method, args)

    def configure(self, dual):
        serial, monitors, _, properties = self.display("GetCurrentState")
        if len(monitors) != 2 or properties["layout-mode"] != 1:
            raise RuntimeError("expected two virtual outputs with logical coordinates")
        logical = []
        for (connector, *_), modes, _ in monitors:
            if not connector.startswith("Meta-") or len(modes) != 1:
                raise RuntimeError("refusing non-fixture monitor")
            mode, width, height, _, _, scales, _ = modes[0]
            scale = width // 1280
            if scale not in (1, 2) or scale not in scales or (width, height) != (1280*scale, 800*scale):
                raise RuntimeError(f"unexpected virtual mode {mode}: {scales}")
            if dual or scale == 1:
                logical.append((1280 * (scale - 1), 0, float(scale), 0, scale == 1,
                                [(connector, mode, {})]))
        if sorted(m[2] for m in logical) != ([1, 2] if dual else [1]):
            raise RuntimeError("missing expected virtual scale")
        self.display("ApplyMonitorsConfig", GLib.Variant(
            "(uua(iiduba(ssa{sv}))a{sv})", (serial, 1, logical, {})))
        _, _, current, _ = self.display("GetCurrentState")
        if sorted(m[:5] for m in current) != sorted(m[:5] for m in logical):
            raise RuntimeError(f"unexpected applied topology: {current}")
        print("Mutter applied", [m[:5] for m in current], flush=True)
