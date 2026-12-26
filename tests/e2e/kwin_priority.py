"""#237: priority-only changes on two disposable KWin 6.3+ outputs."""

import json
import os
from pathlib import Path
import socket
import struct
import subprocess

from kwin_reload import active


def doctor(work, *args):
    # Only the runner's sibling virtual KWin, never a default Wayland connection.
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
            or not is_kwin or b"--virtual" not in argv
            or int((proc / "status").read_text().split("PPid:")[1].split()[0]) != os.getppid()):
        raise RuntimeError("expected the private virtual KWin runner")
    with socket.socket(socket.AF_UNIX) as peer:
        peer.connect(str(work / "aerogrid-test"))
        owner, uid, _ = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if (owner, uid) != (pid, os.getuid()):
            raise RuntimeError("unexpected Wayland socket owner")
        return subprocess.check_output(
            ["kscreen-doctor", *args], timeout=5, text=True, pass_fds=(peer.fileno(),),
            env=dict(os.environ, WAYLAND_SOCKET=str(peer.fileno()), QT_QPA_PLATFORM="wayland",
                     KSCREEN_BACKEND_INPROCESS="1"))


def verify(work, adopted, query, wait, children, handles):
    def focused():
        data = adopted()
        return data if active(data, query, handles) else None

    before = wait("native and CLI focus agree", focused, children)
    expected = [["Virtual-0", 1, 0, 0, 1280, 800], ["Virtual-1", 2, 1280, 0, 640, 400]]
    if (before["outputs"] != expected or sorted(w["frame"] for w in before["windows"])
            != [[8, 8, 628, 784], [644, 8, 628, 784]]):
        raise RuntimeError("unexpected initial output or tile geometry")
    seq = before["seq"]
    for step, main in enumerate((1, 0, 1)):
        order = [f"Virtual-{main}", f"Virtual-{1-main}"]
        if step:
            doctor(work, f"output.{order[0]}.priority.1", f"output.{order[1]}.priority.2")
        outputs = json.loads(doctor(work, "--json"))["outputs"]
        if {o["name"]: o["priority"] for o in outputs} != dict(zip(order, (1, 2))):
            raise RuntimeError(f"KScreen did not apply {order}")
        rows = [f"{i+1}|Virtual-{i}|{str(i == main).lower()}" for i in range(2)]

        last = None

        def converged():
            nonlocal last
            data = adopted()
            if not data:
                raise RuntimeError("lost tiled controls")
            if data["seq"] <= seq:
                return None
            if (data["outputs"] != expected or data["windows"] != before["windows"]
                    or data["workspace"] != before["workspace"]
                    or not active(data, query, handles)):
                raise RuntimeError(f"controls changed: {data}")
            monitors = query("list-monitors", "--format", "%{monitor-id}|%{monitor-name}|%{monitor-is-main}")
            state = (data["order"], monitors.splitlines())
            if state != last:
                print("KScreen, QML, daemon:", order, *state, flush=True)
                last = state
            return data if data["order"] == order and monitors.splitlines() == rows else None

        for _ in range(2):
            seq = wait(f"KWin and daemon priority {order}", converged, children, 5)["seq"]
