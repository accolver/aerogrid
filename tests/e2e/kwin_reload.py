"""KWin script replacement and daemon restart checks in the private runner."""

import json
import os
from pathlib import Path
import subprocess


def check_unconfirmed_shutdown(work, args, wal, query, wait, children):
    # The compositor timer restores windows but cannot clear the crashed daemon's WAL.
    # Start a new coordinator on a bus without a bridge so RestoreAll gets no reply.
    journal = wal.read_bytes()
    if len(json.loads(journal)["entries"]) != 2:
        raise RuntimeError("expected both KWin crash records")
    address = f"unix:path={work / 'restart-bus.sock'}"
    bus = subprocess.Popen(["dbus-daemon", "--session", "--nofork", "--nopidfile",
                            f"--address={address}"])
    children.append(bus)

    def no_kwin():
        return subprocess.check_output(
            ["gdbus", "call", "--address", address, "--dest", "org.freedesktop.DBus",
             "--object-path", "/org/freedesktop/DBus",
             "--method", "org.freedesktop.DBus.NameHasOwner", "org.kde.KWin"],
            text=True, timeout=3, stderr=subprocess.STDOUT).strip() == "(false,)"

    wait("isolated restart bus ready without KWin", no_kwin, children)
    restart = subprocess.Popen(args, env=dict(os.environ, DBUS_SESSION_BUS_ADDRESS=address))
    children.append(restart)
    wait("restart without bridge has no windows",
         lambda: query("list-windows", "--all", "--count") == "0", children)
    if wal.read_bytes() != journal:
        raise RuntimeError("KWin startup changed crash records")
    restart.terminate()
    if restart.wait(timeout=6) != 0 or not wal.exists() or wal.read_bytes() != journal:
        raise RuntimeError("unconfirmed KWin shutdown failed to preserve crash records")
    children.remove(restart)
    print("PASS: unconfirmed KWin shutdown preserved both crash records", flush=True)


def active(data, query, handles):
    if data:
        focused = [w["id"] for w in data["windows"] if w["focused"]]
        if len(focused) == 1 and str(handles[focused[0]]) == query(
                "list-windows", "--focused", "--format", "%{window-id-native}"):
            return focused[0]
    return None


def script_toggle(work, wait, children):
    if (not work.match("/tmp/aerogrid-test.*/run")
            or Path(os.environ["XDG_CONFIG_HOME"]) != work.parent / "config"
            or os.environ.get("WAYLAND_DISPLAY") != "aerogrid-test"):
        raise RuntimeError("expected the private KWin runner")
    config = work.parent / "config/kwinrc"

    def call(dest, path, method, *args):
        return subprocess.check_output(["gdbus", "call", "--session", "--dest", dest,
                                        "--object-path", path, "--method", method, *args],
                                       text=True, timeout=3).strip()

    def loaded():
        result = call("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting.isScriptLoaded",
                      "aerospace-rs")
        return {"(true,)": True, "(false,)": False}[result]

    def toggle(enabled):
        owner = call("org.freedesktop.DBus", "/org/freedesktop/DBus",
                     "org.freedesktop.DBus.GetConnectionUnixProcessID", "org.kde.KWin")
        if owner != f"(uint32 {int(os.environ['AEROGRID_SHELL_PID'])},)":
            raise RuntimeError("KWin bus owner is not the private compositor")
        settings = config.read_text()
        key = "aerospace-rsEnabled="
        old = key + str(not enabled).lower()
        if settings.splitlines().count(old) != 1 or loaded() == enabled:
            raise RuntimeError("unexpected KWin script state")
        config.write_text(settings.replace(old, key + str(enabled).lower()))
        call("org.kde.KWin", "/KWin", "org.kde.KWin.reconfigure")
        wait(f"KWin script loaded={enabled}", lambda: loaded() == enabled, children)

    return toggle


def replace_script(work, wait, children, snapshot, hidden, query, events, before, last_focus, pid,
                   checkpoints, shortcut=False):
    toggle = script_toggle(work, wait, children)
    originals = {w["id"]: w for w in before["windows"]}
    handles = {key: w["handle"] for key, w in originals.items()}

    def fresh(data, seq):
        if not data:
            return False
        if data["instance"] != before["instance"]:
            raise RuntimeError("KWin observer restarted")
        return data["seq"] > seq and all(
            w["title"] == originals[w["id"]]["title"] and w["frame"] == originals[w["id"]]["frame"]
            for w in data["windows"])

    def visible(seq, focus=False):
        data = snapshot()
        if (fresh(data, seq) and all(not w["minimized"] and w["flags"] == originals[w["id"]]["flags"]
                                    for w in data["windows"])
                and (not focus or active(data, query, handles) == last_focus)):
            return data
        return None

    def journal():
        data = json.loads((work / "recovery.json").read_text())
        if data["daemon_pid"] != pid:
            raise RuntimeError("daemon changed during script replacement")
        return data

    def rehidden(seq, wal_seq):
        data = hidden()
        return data if fresh(data, seq) and data["wal_seq"] > wal_seq else None

    def switch(name):
        offset = events.stat().st_size
        query("workspace", name)
        wait(f"new workspace {name} event after replacement", lambda: any(
            json.loads(line).get("workspace") == name
            for line in events.read_bytes()[offset:].splitlines()), children)

    def dispatch(stage, seq, baseline):
        from kwin_shortcut import invoke, registered
        target = wait(f"{stage}: registered Ctrl+Alt+Shift+9", lambda: registered(work), children)
        shown = wait(f"{stage}: exact visible tiles and focus", lambda: visible(seq, True), children)
        if (sorted(w["frame"] for w in shown["windows"]) != [[8, 8, 628, 784], [644, 8, 628, 784]]
                or query("list-workspaces", "--focused", "--format", "%{workspace}") != "1"):
            raise RuntimeError("expected exact workspace 1 tiles before invocation")
        if (work / "recovery.json").exists():
            state = journal()
            if state["entries"] or state["wal_seq"] != baseline:
                raise RuntimeError("unexpected visible workspace journal")
        offset = events.stat().st_size
        invoke(*target)

        def switched():
            fresh_events = [json.loads(line) for line in events.read_bytes()[offset:].splitlines()]
            return fresh_events == [
                {"event": "binding-triggered", "mode": "main", "binding": "alt-ctrl-shift-9"},
                {"event": "focused-workspace-changed", "prevWorkspace": "1", "workspace": "2"},
            ] and query("list-workspaces", "--focused", "--format", "%{workspace}") == "2"

        wait(f"{stage}: invokeShortcut switched to workspace 2", switched, children)

        def inactive():
            data = rehidden(shown["seq"], baseline)
            if data and not any(w["focused"] for w in data["windows"]):
                return data
            return None

        return wait(f"{stage}: exact hidden tiles, no fixture focus and fresh WAL", inactive, children)

    parked = (dispatch("before replacement", before["seq"], 0) if shortcut else
              wait("both clients hidden before script unload", hidden, children))
    for cycle in (1, 2):
        prefix = f"reload_{cycle}_"
        checkpoints[prefix + "parked_seq"] = parked["seq"]
        toggle(False)
        fence = wait("observer after unload", snapshot, children)
        # The latest line may predate reconfigure. Only a later tick can prove restoration.
        checkpoints[prefix + "fence_seq"] = fence["seq"]
        shown = wait("unload restored both frames and original flags",
                     lambda: visible(max(fence["seq"], parked["seq"])), children)
        checkpoints[prefix + "shown_seq"] = shown["seq"]
        baseline = journal()["wal_seq"]
        toggle(True)
        parked = wait("replacement automatically re-hid both clients with fresh WAL",
                      lambda: rehidden(shown["seq"], baseline), children)
        checkpoints[prefix + "rehidden_seq"] = parked["seq"]
    switch("1")
    shown = wait("replacement restored both frames, flags and focus",
                 lambda: visible(parked["seq"], True), children)

    def pruned():
        data = journal()
        # A native show receipt publishes a newer journal than the hide.
        if not data["entries"] and data["wal_seq"] > parked["wal_seq"]:
            return data["wal_seq"]
        return None

    baseline = wait("same daemon pruned both entries", pruned, children)
    if shortcut:
        dispatch("after replacement", shown["seq"], baseline)
        return
    switch("2")
    wait("fresh native and journal re-hide after remap",
         lambda: rehidden(shown["seq"], baseline), children)
