"""Black-box, single-display L5 test shared by the GNOME and Aqua runners."""

import json
import os
from pathlib import Path
import subprocess
import sys
import time


def wait(label, probe, processes, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for process in processes:
            if process.poll() is not None:
                raise RuntimeError(f"{process.args[0]} exited with {process.returncode}")
        try:
            result = probe()
            if result:
                print(f"PASS: {label}", flush=True)
                return result
        except (FileNotFoundError, json.JSONDecodeError, subprocess.CalledProcessError):
            pass  # Waiting for the first report, socket, or committed journal.
        time.sleep(0.1)
    raise TimeoutError(label)


def close(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def near(a, b):
    return len(a) == len(b) and all(abs(x - y) <= 1 for x, y in zip(a, b))


def tiled(windows, area):
    """The two actual frames must partition the work area minus configured gaps."""
    x, y, w, h = area
    frames = sorted(window["frame"] for window in windows)
    if any(window["minimized"] for window in windows):
        return False
    left, right = frames
    return (
        near(left, [x + 8, y + 8, (w - 24) / 2, h - 16])
        and near(right, [x + 8 + left[2] + 8, y + 8, (w - 24) / 2, h - 16])
        and right[0] - left[0] - left[2] == 8
    )


def run(work, daemon, cli, fixture_cmd):
    mac = sys.platform == "darwin"
    wal = work / "recovery.json"
    report = work / "frames.json"
    socket = os.environ["AEROSPACE_SOCKET"]
    cfg = work / "aerospace.toml"
    cfg.write_text("""config-version = 2
persistent-workspaces = ['1', '2']
default-root-container-orientation = 'horizontal'
[gaps]
inner.horizontal = 8
inner.vertical = 8
outer.left = 8
outer.right = 8
outer.top = 8
outer.bottom = 8
""")

    def query(*args):
        return subprocess.check_output(
            [cli, *args], text=True, timeout=6, stderr=subprocess.STDOUT
        ).strip()

    args = [daemon, "--config-path", cfg, "--socket", socket, "--wal-path", wal]
    args += ["--backend", "macos", "--no-ax-prompt"] if mac else ["--backend", "gnome"]
    children = []
    try:
        manager = subprocess.Popen(args)
        children.append(manager)

        def connected():
            names = query("list-monitors", "--format", "%{monitor-name}").splitlines()
            return len(names) == 1 and names[0] != "Wayland Display"

        wait("real single display", connected, children, 30)
        if query("list-modes", "--current") != "main" or query("config", "--config-path") != str(cfg):
            raise RuntimeError("unexpected active mode or config path")
        query("workspace", "1")
        fixture = subprocess.Popen(fixture_cmd)
        children.append(fixture)

        def snapshot():
            data = json.loads(report.read_text())
            windows = [w for w in data["windows"] if w["pid"] == fixture.pid]
            if len(windows) != 2 or len({w["id"] for w in windows}) != 2:
                return None
            data["windows"] = sorted(windows, key=lambda w: w["id"])
            return data

        def adopted():
            data = snapshot()
            if not data or not tiled(data["windows"], data["area"]):
                return None
            ids = query("list-windows", "--workspace", "1", "--pid", str(fixture.pid),
                        "--format", "%{window-id-native}").splitlines()
            return data if sorted(map(int, ids)) == [w["id"] for w in data["windows"]] else None

        before = wait("two native IDs adopted and tiled with 8px gaps", adopted, children)
        original = {w["id"]: w["frame"] for w in before["windows"]}
        (work / "before.json").write_text(json.dumps(before))
        events = work / "subscribe.jsonl"
        with events.open("w") as out:
            subscriber = subprocess.Popen([cli, "subscribe", "focused-workspace-changed"], stdout=out)
        children.append(subscriber)

        def observed(name):
            return any(json.loads(line).get("workspace") == name for line in events.read_text().splitlines())

        wait("initial workspace event", lambda: observed("1"), children)
        query("workspace", "2")
        wait("workspace change event", lambda: observed("2"), children)

        def hidden():
            data = snapshot()
            journal = json.loads(wal.read_text())
            if not data or data["seq"] <= before["seq"] or journal["daemon_pid"] != manager.pid:
                return None
            entries = {e["handle"]: e for e in journal["entries"] if e["pid"] == fixture.pid}
            if entries.keys() != original.keys():
                return None
            for window in data["windows"]:
                entry = entries.get(window["id"])
                if not entry or entry["hide_method"] != ("CornerPark" if mac else "WaylandMinimize"):
                    return None
                if mac:
                    pos = entry["parked_corner_pos"]
                    if not pos or not near(window["frame"][:2], [pos["x"], pos["y"]]):
                        return None
                    if near(window["frame"], original[window["id"]]):
                        return None
                elif not window["minimized"]:
                    return None
            return data

        parked = wait("journal and native hide evidence for both windows", hidden, children)
        (work / "hidden.json").write_text(json.dumps(parked))
        if mac and not subprocess.run(
            ["pgrep", "-P", str(manager.pid), "-f", "/aerospaced-watchdog"], timeout=3
        ).returncode == 0:
            raise RuntimeError("watchdog is not running")
        close(subscriber)
        children.remove(subscriber)
        manager.kill()
        if manager.wait(timeout=5) != -9:
            raise RuntimeError("daemon did not exit via SIGKILL")
        children.remove(manager)

        def restored():
            data = snapshot()
            return (data and data["seq"] > parked["seq"] and (not mac or not wal.exists())
                    and all(not w["minimized"] and near(w["frame"], original.get(w["id"], []))
                            for w in data["windows"]))

        wait("both original frames restored after SIGKILL", restored, children, 15 if mac else 7)
    finally:
        for child in reversed(children):
            close(child)


if __name__ == "__main__":
    run(Path(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4:])
