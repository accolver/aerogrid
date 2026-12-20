"""Opt-in release measurements inside the private Wayland runner."""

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


def idle_cpu(manager, proc):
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
    hz = os.sysconf("SC_CLK_TCK")
    cpu = 100 * (final - initial) / hz / seconds
    print(f"idle {seconds:.3f}s: {final - initial} ticks at {hz} Hz, {cpu:.5f}% of one CPU",
          flush=True)
    return cpu


def logical_windows(query):
    rows = query("list-windows", "--workspace", "1", "--format",
                 "%{window-id-native}|%{app-pid}|%{window-title}").splitlines()
    return sorted((int(handle), int(pid), title)
                  for handle, pid, title in (row.split("|", 2) for row in rows))


def launch(work, fixture_cmd, children, kde, wait):
    clients = []
    owners = {}
    for index in range(15):
        client = subprocess.Popen([*fixture_cmd, str(index)])
        children.append(client)
        clients.append(client)
        for number in range(index, 50, 15):
            owners[f"AeroGridFixture-{number}"] = client.pid

    def mapped():
        data = latest(work, kde)
        if not data or len(data["windows"]) != 50:
            return None
        windows = data["windows"]
        if (len({w["id"] for w in windows}) != 50
                or {w["title"]: w["pid"] for w in windows} != owners):
            raise RuntimeError("unexpected native fixture identities")
        return {w["id"]: (w["pid"], w["title"]) for w in windows}

    return clients, wait("all GTK documents mapped", mapped, children, 30)


def adopt(work, identities, children, query, kde, wait):
    previous = None

    def adopted():
        nonlocal previous
        data = latest(work, kde)
        if not data:
            return None
        windows = data["windows"]
        if len(windows) != 50 or {w["id"]: (w["pid"], w["title"]) for w in windows} != identities:
            raise RuntimeError("original native identity changed during adoption")
        x, y, width, height = data["area"]
        # The 8000 px inset work area splits into 50 slots. Each internal
        # edge contributes half the 8 px gap; outside edges have no padding.
        if width != 8016:
            raise RuntimeError(f"unexpected work area {data['area']}")
        for i, w in enumerate(sorted(windows, key=lambda w: w["frame"][0])):
            left, right = (4 if i else 0), (4 if i < 49 else 0)
            expected = [x + 8 + 160 * i + left, y + 8, 160 - left - right, height - 16]
            if w["minimized"] or w["frame"] != expected:
                return None
            if kde and w["flags"] != [False, False, w["title"] == "AeroGridFixture-1"]:
                raise RuntimeError("unexpected initial KWin flags")
        rows = logical_windows(query)
        if (len(rows) != 50 or len({handle for handle, _, _ in rows}) != 50
                or {(pid, title) for _, pid, title in rows} != set(identities.values())):
            return None
        handles = {title: handle for handle, _, title in rows}
        for w in windows:
            w["handle"] = handles[w["title"]]
            if not kde and w["id"] != w["handle"]:
                raise RuntimeError("GNOME native handle mismatch")
        focus = [w["handle"] for w in windows if w["focused"]]
        if len(focus) != 1 or query("list-windows", "--focused", "--format",
                                   "%{window-id-native}") != str(focus[0]):
            return None
        current = sorted(windows, key=lambda w: w["id"])
        if previous and data["seq"] > previous[0] and current == previous[1]:
            return data
        previous = data["seq"], current
        return None

    before = wait("50 exact native tiles, 15 GTK clients and stable focus", adopted, children, 45)
    (work / "before.json").write_text(json.dumps(before))
    return before


def journal_generation(work, pid, expected, minimum):
    journal = json.loads((work / "recovery.json").read_bytes())
    entries = journal["entries"]
    if (journal["daemon_pid"] == pid and journal["wal_seq"] >= minimum
            and len(entries) == len(expected)
            and {(e["handle"], e["pid"]) for e in entries} == expected
            and all(e["hide_method"] == "WaylandMinimize" for e in entries)):
        return journal["wal_seq"]
    return None


class WorkspaceJournal:
    """Track the last accepted workspace journal across switches and rechecks."""

    def __init__(self, work, pid, handles, kde):
        self.work = work
        self.pid = pid
        self.handles = handles
        self.kde = kde
        self.hidden = False
        self.generation = 0

    def observe(self, hidden):
        # KWin commits a fresh release proof on show; GNOME may prune in
        # place. Only a successful observation consumes the transition.
        advance = hidden != self.hidden and (hidden or self.kde)
        generation = journal_generation(self.work, self.pid, self.handles if hidden else set(),
                                        self.generation + int(advance))
        if generation is None:
            return False
        self.hidden = hidden
        self.generation = generation
        return True


def measure(work, manager, clients, cli, query, before, kde, checkpoints):
    proc = Path("/proc") / str(manager.pid)
    original = {w["id"]: w for w in before["windows"]}
    loaded = len(clients) > 1
    handles = {(w["handle"], w["pid"]) for w in original.values()}
    logical = sorted((w["handle"], w["pid"], w["title"]) for w in original.values())
    seq = before["seq"]
    journal = WorkspaceJournal(work, manager.pid, handles, kde)
    probes = []

    def native(hidden, expected_focus=None):
        nonlocal seq
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if manager.poll() is not None or any(client.poll() is not None for client in clients):
                raise RuntimeError("lost daemon or fixture")
            start = time.monotonic_ns()
            data = latest(work, kde)
            probes.append(time.monotonic_ns() - start)
            if data and data["seq"] > seq:
                seq = data["seq"]
                windows = data["windows"]
                if (len(windows) != len(original) or {w["id"] for w in windows} != original.keys()
                        or any(w["pid"] != original[w["id"]]["pid"] or w["title"] != original[w["id"]]["title"]
                               for w in windows)):
                    raise RuntimeError("original native identity changed")
                active = [w for w in windows if w["focused"]]
                if (len(active) == int(not hidden) and all(
                        w["minimized"] == hidden
                        and ((hidden and not loaded) or w["frame"] == original[w["id"]]["frame"])
                        and (not kde or w["flags"] == ([True] * 3 if hidden else original[w["id"]]["flags"]))
                        for w in windows)):
                    focused = None if hidden else original[active[0]["id"]]["handle"]
                    if expected_focus is None or focused == expected_focus:
                        return time.monotonic_ns(), focused
            time.sleep(0.005)
        raise TimeoutError(f"native hidden={hidden}, last frame={seq}")

    def verify(name, focused):
        # Read before any CLI probes can cause another layout.
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if journal.observe(hidden=name == "2"):
                break
            time.sleep(0.005)
        else:
            raise TimeoutError(f"workspace {name} journal after {journal.generation}")
        if query("list-workspaces", "--focused", "--format", "%{workspace}") != name:
            raise RuntimeError("wrong logical workspace")
        if loaded and logical_windows(query) != logical:
            raise RuntimeError("window handle, PID or title mapping changed")
        if name == "1" and (focused != initial_focus or query(
                "list-windows", "--focused", "--format", "%{window-id-native}") != str(focused)):
            raise RuntimeError("native and logical focus did not return to the original window")

    samples = {"2": [], "1": []}
    observations = {"2": [], "1": []}
    memory_samples = [memory(proc)]
    pre_mapped = os.environ["AEROGRID_BUDGETS"] == "loaded"
    if pre_mapped:
        # Preserve a separate resource sample even if a later switch fails.
        cpu = idle_cpu(manager, proc)
        memory_samples.append(memory(proc))
        print(f"before/after idle private/PSS/RSS KiB {memory_samples}", flush=True)
        seq = latest(work, kde)["seq"]
    report("process probe /bin/true", [timed(["/bin/true"])[1] for _ in range(100)])
    adopted_focus = None
    if loaded:
        adopted_focus, = [w["handle"] for w in original.values() if w["focused"]]
    _, initial_focus = native(False, adopted_focus)
    if query("list-windows", "--focused", "--format", "%{window-id-native}") != str(initial_focus):
        raise RuntimeError("initial focus mismatch")
    for pair in range(102):
        for name in ("2", "1"):
            checkpoints.update(pair=pair, workspace=int(name), previous_seq=seq, previous_wal=journal.generation)
            start, elapsed = timed([cli, "workspace", name])
            observed, focus = native(name == "2", initial_focus if name == "1" else None)
            if pre_mapped:
                # Separate settled switches from the faster loaded-live stress
                # case. Keep the first observation timestamp, never time validation.
                native(name == "2", focus)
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
    if not pre_mapped:
        cpu = idle_cpu(manager, proc)
        memory_samples.append(memory(proc))
        seq = latest(work, kde)["seq"]
        _, focus = native(False, initial_focus)
        verify("1", focus)
    peak = tuple(map(max, zip(*memory_samples)))
    print(f"max sampled private/PSS/RSS KiB {peak}", flush=True)
    if cpu >= 0.1:
        failed.append("idle CPU")
    if max(peak) * 1024 >= 15_000_000:
        failed.append(f"{len(original)}-window memory")
    manager.terminate()
    if manager.wait(timeout=10):
        raise RuntimeError("daemon SIGTERM failed")
    if failed:
        raise RuntimeError(f"over budget: {failed}")
