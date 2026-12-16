"""Opt-in, two-surface release measurements inside the private Wayland runner."""

import json
import math
import os
from pathlib import Path
import select
import subprocess
import time


def timed(argv):
    # Popen.wait(timeout=...) uses exponential polling on older Python versions.
    env = os.environ.copy()
    # Keep optional compositor package search paths out of the process benchmark.
    env.pop("LD_LIBRARY_PATH", None)
    start = time.monotonic_ns()
    with subprocess.Popen(argv, env=env) as child:
        try:
            with os.fdopen(os.pidfd_open(child.pid), "rb", buffering=0) as fd:
                if not select.select([fd], [], [], 5)[0]:
                    raise TimeoutError(argv)
            status = child.wait()
            elapsed = time.monotonic_ns() - start
        finally:
            if child.poll() is None:
                child.kill()
    if status:
        raise subprocess.CalledProcessError(status, argv)
    return start, elapsed


def report(label, values):
    ordered = sorted(values)
    times = [ordered[math.ceil(len(values) * q / 100) - 1] / 1e6 for q in (50, 95, 99)]
    print(f"{label} n={len(values)} ms p50/p95/p99: {times}", flush=True)
    return times[1]


def latest(work, kde):
    if not kde:
        return json.loads((work / "frames.json").read_bytes())
    # Read only complete records from the tail, including after a minute idle.
    with (work / "shell.log").open("rb") as log:
        log.seek(max(0, os.fstat(log.fileno()).st_size - 65536))
        for line in reversed(log.read(65536).split(b"\n")[:-1]):
            if b"AG-FRAMES:" in line:
                return json.loads(line.split(b"AG-FRAMES:", 1)[1])
    return None


def memory(proc):
    fields = {row[0]: int(row[1]) for line in (proc / "smaps_rollup").read_text().splitlines()
              if (row := line.split())[0] in ("Private_Clean:", "Private_Dirty:", "Private_Hugetlb:",
                                              "Pss:", "Rss:")}
    private = fields["Private_Clean:"] + fields["Private_Dirty:"] + fields.get("Private_Hugetlb:", 0)
    return private, fields["Pss:"], fields["Rss:"]


def ticks(proc):
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    return fields[19], int(fields[11]) + int(fields[12])


def measure(work, manager, fixture, cli, query, before, kde, checkpoints):
    proc = Path("/proc") / str(manager.pid)
    original = {w["id"]: w for w in before["windows"]}
    handles = {w["handle"] for w in original.values()}
    seq = before["seq"]
    wal_seq = -1
    probes = []

    def native(hidden, expected_focus=None):
        nonlocal seq
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if manager.poll() is not None or fixture.poll() is not None:
                raise RuntimeError("lost daemon or fixture")
            start = time.monotonic_ns()
            data = latest(work, kde)
            probes.append(time.monotonic_ns() - start)
            if data and data["seq"] > seq:
                seq = data["seq"]
                windows = data["windows"]
                if (len(windows) != 2 or {w["id"] for w in windows} != original.keys()
                        or any(w["pid"] != fixture.pid or w["title"] != original[w["id"]]["title"]
                               for w in windows)):
                    raise RuntimeError("original native identity changed")
                active = [w for w in windows if w["focused"]]
                if (len(active) == int(not hidden) and all(
                        w["minimized"] == hidden
                        and (hidden or w["frame"] == original[w["id"]]["frame"])
                        and (not kde or w["flags"] == ([True] * 3 if hidden else original[w["id"]]["flags"]))
                        for w in windows)):
                    focused = None if hidden else original[active[0]["id"]]["handle"]
                    if expected_focus is None or focused == expected_focus:
                        return time.monotonic_ns(), focused
            time.sleep(0.005)
        raise TimeoutError(f"native hidden={hidden}, last frame={seq}")

    def verify(name, focused):
        nonlocal wal_seq
        # A show prunes the preceding hide's generation. Only hides must
        # advance it. Read before any CLI probes can cause another layout.
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            journal = json.loads((work / "recovery.json").read_bytes())
            entries = journal["entries"]
            expected = handles if name == "2" else set()
            if (journal["daemon_pid"] == manager.pid and journal["wal_seq"] >= wal_seq + int(name == "2")
                    and len(entries) == len(expected) and {e["handle"] for e in entries} == expected
                    and all(e["pid"] == fixture.pid and e["hide_method"] == "WaylandMinimize"
                            for e in entries)):
                wal_seq = journal["wal_seq"]
                break
            time.sleep(0.005)
        else:
            raise TimeoutError(f"workspace {name} journal after {wal_seq}")
        if query("list-workspaces", "--focused", "--format", "%{workspace}") != name:
            raise RuntimeError("wrong logical workspace")
        if name == "1" and (focused != initial_focus or query(
                "list-windows", "--focused", "--format", "%{window-id-native}") != str(focused)):
            raise RuntimeError("native and logical focus did not return to the original window")

    samples = {"2": [], "1": []}
    observations = {"2": [], "1": []}
    memory_samples = [memory(proc)]
    report("process probe /bin/true", [timed(["/bin/true"])[1] for _ in range(100)])
    _, initial_focus = native(False)
    if query("list-windows", "--focused", "--format", "%{window-id-native}") != str(initial_focus):
        raise RuntimeError("initial focus mismatch")
    for pair in range(102):
        for name in ("2", "1"):
            checkpoints.update(pair=pair, workspace=int(name), previous_seq=seq, previous_wal=wal_seq)
            start, elapsed = timed([cli, "workspace", name])
            observed, focus = native(name == "2", initial_focus if name == "1" else None)
            verify(name, focus)
            memory_samples.append(memory(proc))
            if pair >= 2:
                samples[name].append(elapsed)
                observations[name].append(observed - start)

    failed = []
    for name in samples:
        if report(f"workspace {name} CLI exit", samples[name]) >= 5:
            failed.append(f"workspace {name} CLI")
        report(f"workspace {name} sampled native upper bound (100 ms observer)", observations[name])
    report("observer read/parse probe", probes)
    identity, initial = ticks(proc)
    start = time.monotonic()
    try:
        manager.wait(timeout=60)
    except subprocess.TimeoutExpired:
        pass
    else:
        raise RuntimeError("daemon exited during idle interval")
    seconds = time.monotonic() - start
    final_identity, final = ticks(proc)
    if identity != final_identity or final < initial:
        raise RuntimeError("daemon changed during idle interval")
    memory_samples.append(memory(proc))
    seq = latest(work, kde)["seq"]
    _, focus = native(False, initial_focus)
    verify("1", focus)
    hz = os.sysconf("SC_CLK_TCK")
    cpu = 100 * (final - initial) / hz / seconds
    peak = tuple(map(max, zip(*memory_samples)))
    print(f"idle {seconds:.3f}s: {final - initial} ticks at {hz} Hz, {cpu:.5f}% of one CPU; "
          f"max sampled private/PSS/RSS KiB {peak}", flush=True)
    if cpu >= 0.1:
        failed.append("idle CPU")
    if max(peak) * 1024 >= 15_000_000:
        failed.append("two-window memory")
    manager.terminate()
    if manager.wait(timeout=10):
        raise RuntimeError("daemon SIGTERM failed")
    if failed:
        raise RuntimeError(f"over budget: {failed}")
