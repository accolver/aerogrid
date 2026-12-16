"""Temporary output changes on the private headless Mutter instance only."""

import json
import os
import re
import signal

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

    def configure(self, dual, primary=1):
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
                logical.append((1280 * (scale - 1), 0, float(scale), 0, scale == primary,
                                [(connector, mode, {})]))
        if sorted(m[2] for m in logical) != ([1, 2] if dual else [1]):
            raise RuntimeError("missing expected virtual scale")
        self.display("ApplyMonitorsConfig", GLib.Variant(
            "(uua(iiduba(ssa{sv}))a{sv})", (serial, 1, logical, {})))
        _, _, current, _ = self.display("GetCurrentState")
        if sorted(m[:5] for m in current) != sorted(m[:5] for m in logical):
            raise RuntimeError(f"unexpected applied topology: {current}")
        print("Mutter applied", [m[:5] for m in current], flush=True)


def occupied(outputs, snapshot, query, wait, children, manager, wal,
             fixture, control, migrant, logical, *, pending):
    """Remove a populated secondary while the focused control remains on 1×."""
    pid = fixture.pid

    def windows(data):
        return {w["id"]: w for w in data["windows"]}

    def membership():
        rows = query("list-windows", "--all", "--format",
                     "%{app-pid}|%{window-id-native}|%{workspace}|%{monitor-id}")
        return sorted(row for row in rows.splitlines() if row.startswith(f"{pid}|"))

    def single(area):
        x, y, width, height = area
        return [x + 8, y + 8, width - 16, height - 16]

    def destination():
        rows = membership()
        control_row = f"{pid}|{control}|1|1"
        if len(rows) != 2 or rows.count(control_row) != 1:
            return None
        rows.remove(control_row)
        _, handle, workspace, monitor = rows[0].split("|")
        if handle == str(migrant) and workspace != "1" and monitor == "2":
            return workspace
        return None

    def split(primary):
        data = snapshot()
        if not data or data["seq"] <= previous or data["primary"] != primary:
            return None
        native = windows(data)
        if set(native) != {control, migrant} or any(w["minimized"] for w in native.values()):
            return None
        if not native[control]["focused"] or native[migrant]["focused"]:
            return None
        if data["outputs"] != [[0, 0, 1280, 800], [1280, 0, 1280, 800]]:
            return None
        flags = query("list-monitors", "--format", "%{monitor-id}|%{monitor-is-main}")
        if flags.splitlines() != [f"{n}|{str(n == primary).lower()}" for n in (1, 2)]:
            return None
        if [native[key]["frame"] for key in (control, migrant)] != list(map(single, data["areas"])):
            return None
        workspace = destination()
        return (data, workspace) if workspace else None

    def confirmed(primary):
        # A single frame can precede the panel's strut change. Require the
        # panel on the new primary and two independent compositor reports.
        last = None

        def probe():
            nonlocal last
            result = split(primary)
            if not result:
                last = None
                return None
            data, workspace = result
            areas = data["areas"]
            if not (areas[primary - 1][1] > 0 and areas[2 - primary][1] == 0):
                return None
            if last and data["seq"] > last[0] and workspace == last[1]:
                return result
            last = data["seq"], workspace
            return None

        result = wait(f"primary {primary}× with both tiles", probe, children)
        print("Native split", result[0], flush=True)
        return result

    def reassigned():
        return membership() == sorted([f"{pid}|{control}|1|1", f"{pid}|{migrant}|{workspace}|1"])

    def move():
        query("move-node-to-monitor", "--window-id", logical, "--fail-if-noop", "2")

    initial = snapshot()
    previous = initial["seq"]
    fixed = single(initial["areas"][0])
    if pending:
        # The private compositor's Wayland trace proves it actually sent the
        # new size to this surface. CLI membership alone only proves intent.
        trace = wal.parent / "shell.log"
        title = re.escape(windows(initial)[migrant]["title"])
        surfaces = set(re.findall(rf'(xdg_toplevel[@#]\d+)\.set_title\("{title}"\)',
                                  trace.read_text(errors="replace")))
        if len(surfaces) != 1:
            raise RuntimeError(f"expected a unique fixture toplevel, got {surfaces}")
        width, height = single(initial["areas"][1])[2:]
        configure = re.compile(rf'{surfaces.pop()}\.configure\({width},\s*{height},')

        def dispatched():
            with trace.open("rb") as log:
                log.seek(offset)
                return configure.search(log.read().decode(errors="replace"))

        # Pause only our child. Both surfaces share the process and cannot
        # commit a resize until after Mutter and the daemon see one output.
        def stopped():
            child, status = os.waitpid(pid, os.WUNTRACED | os.WNOHANG)
            return child == pid and os.WIFSTOPPED(status) and os.WSTOPSIG(status) == signal.SIGSTOP

        def uncommitted():
            data = snapshot()
            if not data or data["seq"] <= previous or set(windows(data)) != {control, migrant}:
                return None
            size = windows(data)[migrant]["frame"][2:]
            if size == windows(initial)[migrant]["frame"][2:] and size != single(data["areas"][1])[2:]:
                return data
            return None

        def detached():
            data = snapshot()
            return (data and data["seq"] > previous and len(data["outputs"]) == 1
                    and query("list-monitors", "--count") == "1" and reassigned())

        try:
            fixture.send_signal(signal.SIGSTOP)
            wait("fixture stopped", stopped, children, 2)
            offset = trace.stat().st_size
            move()
            workspace = wait("daemon moved window to 2×", destination, children, 2)
            wait("Mutter sent target xdg_toplevel.configure", dispatched, children, 2)
            previous = snapshot()["seq"]
            previous = wait("resize still uncommitted", uncommitted, children, 2)["seq"]
            outputs.configure(False)
            wait("workspace reassigned before client resumes", detached, children, 2)
        finally:
            fixture.send_signal(signal.SIGCONT)
        previous = snapshot()["seq"]
    else:
        move()
        data, workspace = confirmed(1)
        for primary in (2, 1):
            previous = data["seq"]
            outputs.configure(True, primary=primary)
            data, actual = confirmed(primary)
            if actual != workspace:
                raise RuntimeError("primary change reassigned the secondary workspace")
        previous = data["seq"]
        outputs.configure(False)

    def removed():
        data = snapshot()
        if not data or data["seq"] <= previous or data["outputs"] != [[0, 0, 1280, 800]]:
            return None
        native = windows(data)
        if set(native) != {control, migrant} or not native[migrant]["minimized"]:
            return None
        if native[control]["minimized"] or native[control]["frame"] != fixed:
            return None
        if not reassigned():
            return None
        journal = json.loads(wal.read_text())
        entries = [(e["pid"], e["handle"], e["hide_method"]) for e in journal["entries"]]
        if journal["daemon_pid"] == manager.pid and entries == [(pid, migrant, "WaylandMinimize")]:
            return data
        return None

    hidden = wait("only migrant hidden and journaled on surviving output", removed, children)
    previous = hidden["seq"]
    wait("fresh hide before SIGKILL", removed, children, 2)
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("daemon did not exit via SIGKILL")
    children.remove(manager)
    previous = wait("native pair after daemon exit", snapshot, children, 2)["seq"]

    def recovered():
        data = snapshot()
        if not data or data["seq"] <= previous or data["outputs"] != expected_outputs:
            return None
        native = windows(data)
        if set(native) != {control, migrant} or native[control]["frame"] != fixed:
            return None
        for window in native.values():
            x, y, width, height = window["frame"]
            if window["minimized"] or not any(
                left <= x < x + width <= left + w and top <= y < y + height <= top + h
                for left, top, w, h in expected_outputs
            ):
                return None
        return data

    expected_outputs = [[0, 0, 1280, 800]]
    restored = wait("both original windows reachable", recovered, children, 7)
    print("Recovered", restored, flush=True)
    previous = restored["seq"]
    outputs.configure(True)
    expected_outputs.append([1280, 0, 1280, 800])
    wait("same windows reachable after reconnect", recovered, children)
