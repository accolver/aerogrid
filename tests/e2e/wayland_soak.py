"""Bounded native Wayland churn and disconnect recovery for #33."""

import json
import os
from pathlib import Path
import select
import subprocess
import sys
import time

from wayland_budgets import WorkspaceJournal, latest, logical_windows, memory, ticks


def capture(stream, path):
    # A reader can still finish reading the old inode during rotation.
    log = path.open("wb", buffering=0)
    try:
        while line := stream.readline(65536):
            if ((b"aerospace-rs/contents/ui/main.qml:" in line and b"Error:" in line)
                    or b"JS ERROR:" in line):
                with path.with_suffix(".error").open("wb") as error:
                    error.write(line)
            if log.tell() + len(line) <= 1024 * 1024:
                log.write(line)
                continue
            log.close()
            new = path.with_suffix(".next")
            log = new.open("wb", buffering=0)
            log.write(line)
            new.replace(path)
    finally:
        log.close()


def workspace_event(stream, previous, name):
    deadline = time.monotonic() + 5
    line = bytearray()
    while len(line) < 4096:
        if not select.select([stream], [], [], max(0, deadline - time.monotonic()))[0]:
            raise TimeoutError(f"missing workspace event {previous}->{name}")
        chunk = os.read(stream.fileno(), 4096)
        if not chunk:
            raise RuntimeError("subscription ended")
        line.extend(chunk)
        if b"\n" in line:
            if json.loads(line) != {"event": "focused-workspace-changed",
                                    "prevWorkspace": previous, "workspace": name}:
                raise RuntimeError(f"wrong workspace event: {line!r}")
            return
    raise RuntimeError("oversized workspace event")


def resources(pid):
    proc = Path("/proc") / str(pid)
    return dict(zip(("private_KiB", "pss_KiB", "rss_KiB"), memory(proc)),
                fds=len(os.listdir(proc / "fd")), tasks=len(os.listdir(proc / "task")))


def tiles_match(windows, original, hidden, kde):
    return all(windows[i]["frame"] == w["frame"] and windows[i]["minimized"] == hidden
               and (not hidden or not windows[i]["focused"])
               and (not kde or windows[i]["flags"] == ([True] * 3 if hidden else w["flags"]))
               for i, w in original.items())


def endure(work, manager, children, fixture_cmd, query, cli, before, kde, checkpoints, seconds,
           *, soak_failure=None):
    original = {w["id"]: w for w in before["windows"]}
    logical = sorted((w["handle"], w["pid"], w["title"]) for w in original.values())
    handles = {(handle, pid) for handle, pid, _ in logical}
    x, y, width, height = before["area"]
    if (width != 1280 or sorted(w["frame"] for w in original.values()) !=
            [[x + 8, y + 8, 628, height - 16], [x + 644, y + 8, 628, height - 16]]):
        raise RuntimeError("incorrect initial tile partition")
    subscriber = subprocess.Popen([cli, "subscribe", "focused-workspace-changed"],
                                  stdout=subprocess.PIPE, bufsize=0)
    children.append(subscriber)
    workspace_event(subscriber.stdout, "1", "1")
    seq = before["seq"]
    wal = WorkspaceJournal(work, manager.pid, handles, kde)
    control = None
    focus = None
    logger = int(os.environ["AEROGRID_SOAK_LOG_PID"])

    def observe(hidden, *, adding=None, recovered=False, strict=False):
        nonlocal seq, control
        deadline = time.monotonic() + (7 if recovered else 5)
        while time.monotonic() < deadline:
            os.kill(logger, 0)
            if (work / "shell.error").exists():
                raise RuntimeError("compositor script exception; see shell.error")
            if any(child.poll() is not None for child in children):
                raise RuntimeError("lost daemon, subscriber or GTK process")
            data = latest(work, kde)
            if not data or data["seq"] == seq:
                time.sleep(0.01)
                continue
            # Keep the last evaluated frame off the printed checkpoint path.
            # Empty/stale ticks cannot replace it, and convergence retires it.
            if soak_failure is not None:
                soak_failure["native"] = data
            if (data["seq"] < seq or data["area"] != before["area"]
                    or data.get("instance") != before.get("instance")):
                raise RuntimeError("observer or work area changed")
            seq = data["seq"]
            windows = {w["id"]: w for w in data["windows"]}
            if (len(windows) != len(data["windows"]) or not original.keys() <= windows.keys()
                    or any((windows[i]["pid"], windows[i]["title"]) != (w["pid"], w["title"])
                           for i, w in original.items())):
                raise RuntimeError("original native identity changed")
            extra = [windows[i] for i in windows.keys() - original.keys()]
            matched = tiles_match(windows, original, hidden, kde)
            if strict and not matched:
                raise RuntimeError(f"native state regressed at {seq}")
            if adding:
                if not extra:
                    continue
                candidate, = extra
                if (candidate["pid"] != adding.pid or candidate["title"] != "AeroGridFixture-2"):
                    raise RuntimeError("unexpected control identity")
                if (candidate["frame"] != [x + 8, y + 8, width - 16, height - 16]
                        or not candidate["focused"] or candidate["minimized"]
                        or (kde and candidate["flags"] != [False] * 3)):
                    continue
                control = candidate
            if extra != ([control] if control else []):
                raise RuntimeError("visible control changed")
            active = [i for i in original if windows[i]["focused"]]
            if (matched and len(active) == int(not hidden and not control)
                    and (not active or focus is None or active == [focus])):
                if soak_failure is not None:
                    soak_failure.clear()
                return active[0] if active else None
            if strict:
                raise RuntimeError(f"native state regressed at {seq}")
        raise TimeoutError(f"native hidden={hidden}, recovered={recovered}, seq={seq}")

    def journal(hidden, strict=False):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if wal.observe(hidden):
                return
            if strict:
                raise RuntimeError("settled journal ownership changed")
            time.sleep(0.01)
        raise TimeoutError(f"journal hidden={hidden} after {wal.generation}")

    def verify(name):
        if (query("list-workspaces", "--focused", "--format", "%{workspace}") != name
                or logical_windows(query) != logical
                or query("list-windows", "--all", "--count") != ("3" if control else "2")):
            raise RuntimeError("logical workspace or original handle mapping changed")
        if name == "1" and query("list-windows", "--focused", "--format",
                                 "%{window-id-native}") != str(original[focus]["handle"]):
            raise RuntimeError("wrong logical focus")

    def switch(name):
        hidden = name == "2"
        checkpoints.update(workspace=name, previous_seq=seq, previous_wal=wal.generation)
        query("workspace", name)
        workspace_event(subscriber.stdout, "1" if hidden else "2", name)
        observe(hidden)
        journal(hidden)
        verify(name)
        observe(hidden, strict=True)
        journal(hidden, strict=True)

    previous = None
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        current = observe(False)
        if query("list-windows", "--focused", "--format", "%{window-id-native}") != str(
                original[current]["handle"]):
            previous = None
            continue
        if current == previous:
            focus = current
            break
        previous = current
    else:
        raise TimeoutError("initial native and logical focus did not settle")
    verify("1")
    observe(False, strict=True)
    shell = int(os.environ["AEROGRID_SHELL_PID"])
    identity = ticks(Path("/proc") / str(shell))[0]
    switches = 0
    start = time.monotonic()

    def sample():
        if ticks(Path("/proc") / str(shell))[0] != identity:
            raise RuntimeError("compositor replaced")
        checkpoints.update(seconds=time.monotonic() - start, switches=switches, seq=seq,
                           wal_seq=wal.generation, daemon=resources(manager.pid), compositor=resources(shell))
        print("SOAK", json.dumps(checkpoints), flush=True)

    sample()
    next_sample = start + 60
    while not switches or time.monotonic() - start < seconds:
        switch("2")
        switch("1")
        switches += 2
        if time.monotonic() >= next_sample:
            sample()
            next_sample = time.monotonic() + 60
    sample()
    switch("2")
    client = subprocess.Popen([*fixture_cmd, "--control"])
    children.append(client)
    observe(True, adding=client, strict=True)
    verify("2")
    if (query("list-windows", "--focused", "--format", "%{app-pid}") != str(client.pid)
            or query("list-windows", "--workspace", "2", "--format", "%{app-pid}") != str(client.pid)):
        raise RuntimeError("logical control focus mismatch")
    journal(True, strict=True)
    subscriber.terminate()
    subscriber.wait(timeout=5)
    children.remove(subscriber)
    observe(True, strict=True)
    journal(True, strict=True)
    manager.kill()
    if manager.wait(timeout=5) != -9:
        raise RuntimeError("expected daemon SIGKILL")
    children.remove(manager)
    after_exit = latest(work, kde)
    if after_exit:
        seq = max(seq, after_exit["seq"])
    observe(False, recovered=True)
    observe(False, recovered=True, strict=True)
    print(f"PASS: {switches} churn switches + final hide; SIGKILL recovered both originals "
          f"and preserved focused control (seq={seq}, wal={wal.generation})", flush=True)


if __name__ == "__main__":
    capture(sys.stdin.buffer, Path(sys.argv[1]))
