"""Run via dbus-run-session on Linux; see LOADED.md for release commands."""

from contextlib import ExitStack
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import idle


def exchange(client, command=None):
    if command is not None:
        print(command, file=client.stdin, flush=True)
    return json.loads(idle.read_reply(client.stdout, 3))


def stop(client):
    client.stdin.close()
    try:
        client.wait(timeout=2)
    except subprocess.TimeoutExpired:
        client.kill()
        raise


def resources(pid):
    ticks, private, fds, tasks = idle.sample(pid)
    rollup = Path(f"/proc/{pid}/smaps_rollup").read_text()
    mem = {line.split(":")[0]: int(line.split()[1]) for line in rollup.splitlines()
           if line.startswith(("Pss:", "Rss:"))}
    print(f"KiB private={private} PSS={mem['Pss']} RSS={mem['Rss']} "
          f"fds={fds} tasks={len(tasks)} ticks={ticks}", flush=True)
    return ticks, mem


def writes(pid):
    counters = dict(line.split() for line in Path(f"/proc/{pid}/io").read_text().splitlines())
    return int(counters["syscw:"]), int(counters["wchar:"])


def report(label, samples):
    samples.sort()
    values = [samples[math.ceil(len(samples) * q) - 1] for q in (.5, .95, .99)]
    print(label, len(samples), "ms p50/p95/p99", *[f"{v:.3f}" for v in values],
          flush=True)
    return values[1]


def measure(daemon, env, cli, probe=None):
    query = idle.ready(daemon, env, cli)
    owners = {}
    groups = {1: set(), 2: set()}
    clients = []
    failures = []

    def converge(visible, *, restore=False, first_map=None, recheck=False):
        deadline = time.monotonic() + 3
        ids = json.dumps(list(owners))
        while time.monotonic() < deadline:
            focus, mapped = exchange(clients[0], ids)
            if first_map is not None and visible.intersection(mapped):
                first_map.append((time.perf_counter_ns() - start) / 1e6)
                first_map = None
            if set(mapped) == visible and (restore or not visible or focus in visible):
                return time.perf_counter_ns()
            if recheck:
                break
        raise RuntimeError(f"expected={visible}, mapped={mapped}, focus={focus}")

    def journal(hidden):
        expected = sorted([win, owners[win]] for win in hidden)
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            state = exchange(clients[0], "wal")
            if state and state[0] == daemon.pid and sorted(state[1]) == expected:
                return
        raise RuntimeError(f"expected hidden={expected}, got {state}")

    with ExitStack() as stack:
        for workspace, counts in [(1, [4] + [3] * 7), (2, [4] * 4 + [3] * 3)]:
            query("workspace", str(workspace))
            if workspace == 2:
                converge(set())
                journal(groups[1])
            for count in counts:
                client = stack.enter_context(subprocess.Popen(
                    [cli.parent / "examples/x11-load-client", str(count)],
                    cwd=env["HOME"], env=dict(env, AEROGRID_TEST_DISPLAY=env["DISPLAY"]),
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True))
                stack.callback(stop, client)
                clients.append(client)
                ids = exchange(client)
                owners.update((win, client.pid) for win in ids)
                groups[workspace].update(ids)
                converge(groups[workspace])
        if len(set(owners.values())) != 15 or len(owners) != 50:
            raise RuntimeError("incomplete client population")
        journal(groups[1])
        query("workspace", "1")
        converge(groups[1])
        journal(groups[2])
        before, memory = resources(daemon.pid)
        start = time.monotonic()
        try:
            daemon.wait(timeout=60)
        except subprocess.TimeoutExpired:
            pass
        else:
            raise RuntimeError("daemon exited during loaded idle sample")
        elapsed = time.monotonic() - start
        after, idle_memory = resources(daemon.pid)
        cpu = 100 * (after - before) / os.sysconf("SC_CLK_TCK") / elapsed
        print(f"loaded idle CPU {cpu:.4f}% over {elapsed:.2f}s", flush=True)
        if cpu >= .1:
            failures.append("idle CPU")
        snapshots = [memory, idle_memory]
        reads = []
        for _ in range(400):
            start = time.perf_counter_ns()
            if query("list-modes", "--current") != "main":
                raise RuntimeError("unexpected mode")
            reads.append((time.perf_counter_ns() - start) / 1e6)
        report("CLI list-modes", reads)
        for mode in ("CLI", "XTEST"):
            replies, mapped, native, verified = [], [], [], []
            calls, chars = writes(daemon.pid)
            for turn in range(400):
                target = 2 - turn % 2
                visible = groups[target]
                hidden = groups[3 - target]
                converge(hidden)
                if mode == "CLI" and probe:
                    probe.begin(turn)
                start = time.perf_counter_ns()
                if mode == "CLI":
                    if probe:
                        probe.switch(target)
                    else:
                        query("workspace", str(target))
                    replies.append((time.perf_counter_ns() - start) / 1e6)
                else:
                    exchange(clients[0], str(target))
                observed = converge(visible, first_map=mapped)
                native.append((observed - start) / 1e6)
                journal(hidden)
                verified.append((time.perf_counter_ns() - start) / 1e6)
                converge(visible, recheck=True)
                if mode == "CLI" and probe:
                    probe.finish(turn, target, replies[-1], native[-1], verified[-1])
                if turn % 100 == 99:
                    snapshots.append(resources(daemon.pid)[1])
            final_calls, final_chars = writes(daemon.pid)
            print(mode, "daemon write calls and bytes/switch",
                  (final_calls - calls) / len(native), (final_chars - chars) / len(native))
            if replies:
                if report("CLI workspace 2 exit", replies[::2]) >= 5:
                    failures.append("CLI workspace 2")
                if report("CLI workspace 1 exit", replies[1::2]) >= 5:
                    failures.append("CLI workspace 1")
                report("CLI exit", replies)
            p95 = report(mode + " first observed map", mapped)
            if mode == "XTEST" and p95 >= 16:
                print("XTEST upper bound inconclusive for dispatch budget")
            report(mode + " native", native)
            report(mode + " native + verified journal", verified)
        for metric in ("Pss", "Rss"):
            if max(s[metric] for s in snapshots) * 1024 >= 15_000_000:
                failures.append(metric)
        daemon.terminate()
        if daemon.wait(timeout=6):
            raise RuntimeError("daemon shutdown failed")
        converge(set(owners), restore=True)
        print("SIGTERM: all 50 windows viewable", flush=True)
    if failures:
        raise RuntimeError(f"TDD §12.2 budget failures: {failures}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        probe = None
        if os.environ.get("AEROGRID_MEASURE_LOADED") == "1":
            sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
            from loaded_timings import Probe
            probe = Probe(Path(directory), "x11")
        idle.run(Path(directory), measure, probe=probe)
