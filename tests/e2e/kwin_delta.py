"""Evidence for #258: private KWin 6.3.6, equal outputs, GTK3."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys


def start_panel(work, children, wait):
    children.append(subprocess.Popen([sys.executable, "-B", __file__]))
    wait("static secondary panel", (work / "panel").exists, children)


def traced_fixture(work, children, fixture_cmd):
    with (work / "bus").open("w") as bus, (work / "gtk").open("w") as trace:
        children.append(subprocess.Popen([
            "dbus-monitor", "--session", "interface='org.aerospace_rs.KWinBridge'",
            "type='method_return',sender='org.aerospace_rs.KWinBridge'"], stdout=bus))
        if os.environ.get("AEROGRID_KWIN_DRAW") == "1":
            fixture_cmd = [*fixture_cmd, "--draw-migrant"]
        return subprocess.Popen(fixture_cmd, stderr=trace, env=dict(os.environ, WAYLAND_DEBUG="client"))


if __name__ == "__main__":
    work = Path(os.environ["XDG_RUNTIME_DIR"])
    delta = int(os.environ["AEROGRID_KWIN_DELTA"])
    if (not work.match("/tmp/aerogrid-test.*/run") or work.resolve() != work
            or work.stat().st_uid != os.getuid() or work.stat().st_mode & 0o077
            or os.environ.get("WAYLAND_DISPLAY") != "aerogrid-test"
            or os.environ.get("AEROGRID_KWIN_OCCUPIED") != "equal"
            or delta not in (0, 1, 2, 18, 19)):
        raise RuntimeError("expected private equal-output runner")
    import gi
    gi.require_version("Gdk", "3.0")
    gi.require_version("Gtk", "3.0")
    gi.require_version("GtkLayerShell", "0.1")
    from gi.repository import Gdk, Gtk, GtkLayerShell as Layer

    display = Gdk.Display.get_default()
    monitor, = (display.get_monitor(i) for i in range(display.get_n_monitors())
                if display.get_monitor(i).get_geometry().x == 1280)
    panel = Gtk.Window()
    Layer.init_for_window(panel)
    Layer.set_monitor(panel, monitor)
    Layer.set_layer(panel, Layer.Layer.TOP)
    Layer.set_keyboard_mode(panel, Layer.KeyboardMode.NONE)
    for edge in (Layer.Edge.RIGHT, Layer.Edge.TOP, Layer.Edge.BOTTOM):
        Layer.set_anchor(panel, edge, True)
    Layer.set_exclusive_zone(panel, 636 - delta)
    panel.set_default_size(636 - delta, 1)
    panel.add(Gtk.Label(label="reserved"))
    panel.show_all()
    panel.get_frame_clock().connect("after-paint", lambda *_: (work / "panel").touch())
    Gtk.main()


def bridge_counts(trace, mark, control, migrant, target):
    """Check the actual offers and both possible native convergence inputs."""
    offers, applied, observed = [], [], []
    lines = trace[trace.rfind(b"\n", 0, mark) + 1:].decode(errors="replace").splitlines()
    replies = {re.search(r"reply_serial=(\d+)", header)[1]: body.strip()
               for header, body in zip(lines, lines[1:])
               if header.startswith("method return") and "reply_serial=" in header}
    for header, body in zip(lines, lines[1:]):
        line = body.strip()
        if not line.startswith('string "{') or not line.endswith('}"'):
            continue
        message = json.loads(line[8:-1])
        if message.get("superseded") or message.get("resync_required"):
            raise RuntimeError("bridge resynchronized during move")
        for command in message.get("commands", []):
            for op in command.get("ops", []):
                if op["internal_id"] == migrant:
                    rect = op["target_rect"]
                    if [rect[k] for k in ("x", "y", "width", "height")] != target:
                        raise RuntimeError(f"unexpected migrant target {op}")
                    offers.append(op["tx_gen"])
        for event in message.get("events", []):
            if event["type"] in ("WindowFocused", "FocusApplied") and event["internal_id"] != control:
                raise RuntimeError(f"focus changed: {event}")
            if event.get("internal_id") != migrant:
                continue
            if event["type"] in ("WindowDestroyed", "WindowCreated", "WindowGone", "WindowHidden"):
                raise RuntimeError(f"unexpected lifecycle event: {event}")
            if event["type"] == "FrameApplied":
                rect = event["observed_rect"]
                results = applied
            elif event["type"] == "WindowGeometryObserved":
                rect = event["rect"]
                results = observed
            else:
                continue
            call = re.search(r" serial=(\d+)", header)
            if not call or replies.get(call[1]) != "boolean true":
                raise RuntimeError(f"unconfirmed feedback: {event}")
            frame = [rect[k] for k in ("x", "y", "width", "height")]
            tx = event.get("tx_gen")
            if not offers or tx != offers[-1]:
                raise RuntimeError(f"unexpected generation: {event}")
            results.append((tx, frame))
            if frame != target and max(abs(a - b) for a, b in zip(frame, target)) <= 2:
                raise RuntimeError(f"nonexact native convergence candidate: {event}")
    print("offers", offers, "FrameApplied", applied, "geometry", observed, flush=True)
    return (len(offers) == len(applied) == 1 and len(observed) == 1
            and observed[0][1] == target)


def gtk_counts(trace, offset, title, delta):
    # Resolve objects by title, never by creation order. KWin's borders are
    # outside the xdg client geometry; measure the baseline on this surface.
    offset = trace.rfind(b"\n", 0, offset) + 1
    trace = trace[:trace.rfind(b"\n") + 1]
    prior = trace[:offset].decode(errors="replace").replace("@", "#")
    top, = set(re.findall(r'(xdg_toplevel#\d+)\.set_title\("' + re.escape(title) + r'"\)', prior))
    xdg, = re.findall(r"(xdg_surface#\d+)\.get_toplevel\(new id " + top + r"\)", prior)
    wl, = re.findall(r"get_xdg_surface\(new id " + xdg + r", (wl_surface#\d+)\)", prior)
    geometry = xdg + r"\.set_window_geometry\(0, 0, (\d+), (\d+)\)"
    width, height = re.findall(geometry, prior)[-1]
    size = f"{int(width) + delta}, {height}"
    offered, acked, committed = [], [], []
    pending = serial = painted = attached = False
    callbacks = set()
    outstanding = []
    after = trace[offset:].decode(errors="replace").replace("@", "#")
    prior_lines = prior.count("\n")
    for index, line in enumerate((prior + after).splitlines()):
        if match := re.search(wl + r"\.frame\(new id (wl_callback#\d+)\)", line):
            callbacks.add(match[1])
        if match := re.search(r"(wl_callback#\d+)\.done\(", line):
            callbacks.discard(match[1])
        if index < prior_lines:
            continue
        if any(obj + ".destroy(" in line for obj in (top, xdg, wl)):
            raise RuntimeError("GTK surface replaced")
        if top + ".configure(" in line:
            outstanding.append(sorted(callbacks))
            pending = top + ".configure(" + size + "," in line
            if not pending:
                raise RuntimeError(f"unexpected GTK configure: {line}")
        if match := re.search(xdg + r"\.configure\((\d+)\)", line):
            if pending:
                offered.append(match[1])
            pending = False
        if match := re.search(xdg + r"\.ack_configure\((\d+)\)", line):
            serial = match[1] if match[1] in offered else None
            if serial:
                acked.append(serial)
        if xdg + ".set_window_geometry(" in line:
            painted = xdg + ".set_window_geometry(0, 0, " + size + ")" in line
            if not painted and (acked or not delta):
                raise RuntimeError(f"unexpected GTK geometry: {line}")
        if wl + ".attach(" in line:
            attached = ".attach(wl_buffer" in line
        if wl + ".commit()" in line:
            if painted and attached and serial:
                committed.append(serial)
            serial = painted = attached = False
    print("GTK", title, size, "configure", offered, "ACK", acked, "commit", committed,
          "pending", outstanding, "still pending", sorted(callbacks), flush=True)
    return offered == acked and (not delta or len(offered) == 1 and offered == committed)


def samples(work, before, start, control, migrant, target):
    ticks = []
    for line in (work / "shell.log").read_text(errors="replace").splitlines():
        if "AG-FRAMES:" not in line or not line.endswith("}"):
            continue
        row = json.loads(line.split("AG-FRAMES:", 1)[1])
        if row["seq"] <= start:
            continue
        windows = {w["id"]: w for w in row["windows"]}
        c, m = windows[control["id"]], windows[migrant["id"]]
        if (row["instance"] != before["instance"] or len(row["windows"]) != 2
                or row["outputs"] != before["outputs"] or row["order"] != before["order"]
                or any(a[k] != b[k] for a, b in ((c, control), (m, migrant)) for k in ("pid", "title"))
                or not c["focused"] or m["focused"] or c["minimized"] or m["minimized"]
                or c["flags"] != control["flags"] or m["flags"] != migrant["flags"]):
            raise RuntimeError(f"focus or identity changed: {row}")
        ticks.append((row["seq"], [c["frame"], m["frame"]]))
    if not ticks:
        raise RuntimeError("no fresh observer ticks")
    matches = [pair == target for _, pair in ticks]
    print("native", len(ticks), "focused ticks,", sum(matches), "exact pairs",
          "last", ticks[-1], flush=True)
    return (matches[-2:] == [True, True] and all(matches[matches.index(True):])
            and [seq for seq, _ in ticks] == list(range(start + 1, ticks[-1][0] + 1)))
