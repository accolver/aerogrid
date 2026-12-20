"""#29: VSCodium (Code OSS), not branded VS Code or a physical desktop."""

import argparse
from functools import partial
import json
import os
from pathlib import Path
import signal
import subprocess as sp
import sys
import tempfile
import time

from Xlib import X, XK, display, error
from Xlib.ext import xtest

from browser import wait_for_workspace


def journal_matches(wal, daemon_pid, target, birth):
    xid, pid, marker = target
    try:
        doc = json.loads(wal.read_text())
    except FileNotFoundError:
        return False
    entries = doc["entries"]
    return (doc["daemon_pid"] == daemon_pid and len(entries) == 1
            and entries[0]["handle"] == xid and entries[0]["pid"] == pid
            and entries[0]["process_start_time"] == birth
            and entries[0]["hide_method"] == {"X11UnmapMarked": marker})


def wait(label, probe):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if result := probe():
            print(label, flush=True)
            return result
        time.sleep(0.05)
    raise RuntimeError(f"timeout: {label}")


def stop(process):
    try:
        os.killpg(process.pid, signal.SIGTERM)
        process.wait(timeout=5)
    except (ProcessLookupError, sp.TimeoutExpired):
        pass
    finally:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait(timeout=3)


def daemon_env(cli):
    return dict(os.environ, AEROGRID_X11_WAL_TIMINGS="1", AEROGRID_X11_WAL_SCHED="1") if cli else None


def transitions(wal, wm, targets, cli, sock, *, timeout=30):
    diagnostic = (cli, sock) if cli else None
    return partial(wait_for_workspace, wal=wal, daemon=wm, targets=targets,
                   diagnostic=diagnostic, timeout=timeout)


def exercise(stack, binary, daemon, cli=None):
    home = Path.home()
    x = display.Display()
    stack.callback(x.close)
    auth = os.environ["XAUTHORITY"]
    os.environ["XAUTHORITY"] = os.devnull
    try:
        display.Display().close()
    except error.DisplayConnectionError:
        pass
    else:
        raise RuntimeError("unauthenticated X connection succeeded")
    finally:
        os.environ["XAUTHORITY"] = auth

    def start(*args, env=None):
        child = sp.Popen(args, start_new_session=True, env=env)
        stack.callback(stop, child)
        return child

    cfg = home / ".aerospace.toml"
    cfg.write_text("""config-version = 2
[mode.main.binding]
alt-h = 'focus left'
alt-l = 'focus right'
alt-shift-2 = 'move-node-to-workspace 2'
alt-1 = 'workspace 1'
alt-2 = 'workspace 2'
""")
    wal = home / "state/recovery.json"
    sock = home / "run/s.sock"
    wm = start(daemon, "--backend", "x11", "--display", os.environ["DISPLAY"],
               "--config-path", cfg, "--socket", sock, "--wal-path", wal,
               env=daemon_env(cli))
    root = x.screen().root
    atom = x.intern_atom

    def prop(w, name):
        p = w.get_full_property(atom(name), X.AnyPropertyType)
        return list(p.value) if p else []

    def frame(w):
        g = w.get_geometry()
        left, right, top, bottom = prop(w, "_GTK_FRAME_EXTENTS") or [0] * 4
        return g.x + left, g.y + top, g.width - left - right, g.height - top - bottom

    def visible(w, show=True):
        return (w.get_attributes().map_state == (X.IsViewable if show else X.IsUnmapped)
                and prop(w, "WM_STATE")[:1] == [1 if show else 3]
                and (atom("_NET_WM_STATE_HIDDEN") in prop(w, "_NET_WM_STATE")) != show)

    def focused(w):
        focus = x.get_input_focus().focus
        while focus not in (root, X.NONE, X.PointerRoot):
            if focus == w:
                return visible(w) and prop(root, "_NET_ACTIVE_WINDOW") == [w.id]
            focus = focus.query_tree().parent
        return False

    def find(predicate):
        for xid in prop(root, "_NET_CLIENT_LIST"):
            w = x.create_resource_object("window", xid)
            try:
                if predicate(w) and focused(w):
                    print("focused XID", xid, "frame", frame(w))
                    return w
            except (error.BadWindow, error.BadDrawable):
                continue  # Transient destroyed during discovery.

    def key(*names):
        codes = [x.keysym_to_keycode(XK.string_to_keysym(name)) for name in names]
        if not all(codes):
            raise ValueError(names)
        for code in codes:
            xtest.fake_input(x, X.KeyPress, code)
        for code in reversed(codes):
            xtest.fake_input(x, X.KeyRelease, code)
        x.sync()

    def title(w):
        return bytes(prop(w, "_NET_WM_NAME"))

    def editor(label):
        data = home / label
        user = data / "User"
        user.mkdir(parents=True)
        (user / "settings.json").write_text(json.dumps({
            "workbench.startupEditor": "none", "workbench.welcomePage.walkthroughs.openOnInstall": False,
            "window.restoreWindows": "none", "window.dialogStyle": "native",
            "window.title": "${activeEditorShort}", "files.simpleDialog.enable": False,
            "telemetry.telemetryLevel": "off", "update.mode": "none",
            "extensions.autoUpdate": False, "extensions.autoCheckUpdates": False,
        }))
        page = home / f"{label}.txt"
        page.write_text("AeroGrid\n")
        child = start(binary, "--ozone-platform=x11", "--disable-extensions",
                      "--user-data-dir", data, "--extensions-dir", data / "extensions",
                      "--new-window", page)

        def ready():
            if child.poll() is not None:
                raise RuntimeError(f"VSCodium exited: {child.returncode}")
            return find(lambda w: prop(w, "_NET_WM_PID") == [child.pid]
                        and page.name.encode() in title(w))

        return child, wait(label, ready)

    full = (0, 0, 1920, 1080)
    wait("WM ready", lambda: prop(root, "_NET_SUPPORTING_WM_CHECK"))
    first, a = editor("fixture-A")
    wait("A full", lambda: frame(a) == full)
    second, b = editor("fixture-B")

    def split():
        return frame(a) == (0, 0, 960, 1080) and frame(b) == (960, 0, 960, 1080)

    wait("split", lambda: split() and focused(b))
    lifetime = "_AEROGRID_WINDOW_LIFETIME"
    marker, control = prop(a, lifetime), prop(b, lifetime)
    targets = {"A": (a.id, first.pid, marker), "B": (b.id, second.pid, control)}
    # On failure sample native state and WAL before cleanup or any daemon query.
    transition = transitions(wal, wm, targets, cli, sock)

    def same_clients():
        return (first.poll() is None and second.poll() is None
                and prop(a, "_NET_WM_PID") == [first.pid] and prop(b, "_NET_WM_PID") == [second.pid]
                and len(marker) == len(control) == 4 and marker != control
                and prop(a, lifetime) == marker and prop(b, lifetime) == control)

    key("Alt_L", "h")
    wait("focus A", lambda: focused(a) and same_clients())

    def tabs(check=wait):
        key("Control_L", "n")
        check("new editor", lambda: focused(a) and b"Untitled" in title(a))
        key("Control_L", "w")
        check("original editor", lambda: focused(a) and b"fixture-A.txt" in title(a))

    tabs()
    key("Control_L", "o")
    dialog = wait("native chooser", lambda: split() and find(
        lambda w: prop(w, "WM_TRANSIENT_FOR") == [a.id]))
    key("Escape")
    wait("dismissed", lambda: dialog.id not in prop(root, "_NET_CLIENT_LIST")
         and split() and focused(a) and same_clients())
    try:
        first.send_signal(signal.SIGSTOP)
        transition("A stopped", lambda: "\nState:\tT" in Path(f"/proc/{first.pid}/status").read_text())
        key("Alt_L", "l")
        transition("focus B during stall", lambda: focused(b))
    finally:
        first.send_signal(signal.SIGCONT)

    def workspace(current, hidden):
        return (same_clients() and focused(current) and visible(hidden, False)
                and frame(current) == full)

    key("Alt_L", "Shift_L", "2")
    transition("move B", lambda: workspace(a, b))
    key("Alt_L", "2")
    transition("remap B", lambda: workspace(b, a))
    key("Alt_L", "1")
    transition("remap A", lambda: workspace(a, b))
    tabs(transition)
    key("Alt_L", "2")
    birth = None

    def journaled():
        nonlocal birth
        # Pin the first sample, including procfs failures in the diagnostic scope.
        if birth is None:
            birth = int(Path(f"/proc/{first.pid}/stat").read_text().rsplit(")", 1)[1].split()[19])
        if not workspace(b, a) or frame(a) != full:
            return False
        return journal_matches(wal, wm.pid, targets["A"], birth)

    transition("A hidden and journaled", journaled)
    b.change_attributes(event_mask=X.StructureNotifyMask | X.PropertyChangeMask)
    g = b.get_geometry()
    wm.kill()
    if wm.wait(timeout=3) != -signal.SIGKILL:
        raise RuntimeError("daemon was not killed")
    wait("watchdog restore", lambda: not wal.exists() and visible(a) and visible(b)
         and same_clients() and frame(a) == frame(b) == full)
    # Check the control through recovery convergence and a final X round trip.
    x.sync()
    while x.pending_events():
        e = x.next_event()
        if (e.type == X.UnmapNotify
                or (e.type == X.PropertyNotify and e.atom in (atom("WM_STATE"), atom("_NET_WM_STATE")))
                or (e.type == X.ConfigureNotify and
                    (e.x, e.y, e.width, e.height) != (g.x, g.y, g.width, g.height))):
            raise RuntimeError("visible control disturbed")
    print("recovered frames", frame(a), frame(b))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("codium", type=Path)
    parser.add_argument("daemon", type=Path)
    parser.add_argument("--diagnostic-cli", type=Path, help="Capture bounded X11 traces after failure snapshots")
    args = parser.parse_args()
    if not os.getuid():
        parser.error("requires a non-root account")
    # Always launch a new authenticated display; never target an inherited desktop.
    with tempfile.TemporaryDirectory(dir="/tmp") as home:
        env = dict(PATH="/usr/bin:/bin", HOME=home, TMPDIR=home, XDG_RUNTIME_DIR=home,
                   LANG="C.UTF-8", GDK_BACKEND="x11", NO_AT_BRIDGE="1")
        sp.run(["xvfb-run", "-a", "-s", "-screen 0 1920x1080x24 -nolisten tcp -noreset",
                "dbus-run-session", "--", sys.executable, "-Bu", "-c",
                "import sys; from contextlib import ExitStack\n"
                "sys.path.insert(0, sys.argv[1]); from code_oss import exercise\n"
                "with ExitStack() as stack:\n"
                "    exercise(stack, *sys.argv[2:])",
                Path(__file__).resolve().parent, args.codium.absolute(), args.daemon.absolute(),
                *([args.diagnostic_cli.absolute()] if args.diagnostic_cli else [])],
               env=env, cwd=home, check=True)
