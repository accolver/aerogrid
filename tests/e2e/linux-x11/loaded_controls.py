"""Opt-in concurrent controls for loaded.py. See CONTROLS.md."""

import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
from time import monotonic_ns as now

import idle
import loaded


def sched(task):
    return list(map(int, (task / "schedstat").read_text().split()))


def daemon_wait(pid):
    waits = {}
    for task in Path(f"/proc/{pid}/task").iterdir():
        try:
            waits[task.name] = sched(task)[1]
        except (FileNotFoundError, ProcessLookupError):
            continue  # Exited during enumeration.
    return waits


def timed(argv, env):
    # No output pipe to fill while waiting for pidfd readiness. Keep stderr visible.
    with os.fdopen(os.memfd_create("cli-output"), "w+b") as output:
        parent = Path("/proc/thread-self")
        before = sched(parent)[1]
        start = now()
        with subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL, stdout=output) as child:
            try:
                spawned = now()
                with os.fdopen(os.pidfd_open(child.pid), "rb", buffering=0) as fd:
                    remaining = 3 - (now() - start) / 1e9
                    if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                        raise TimeoutError(argv)
                    ready = now()
                    parent_wait = sched(parent)[1] - before
                    cpu, wait, slices = sched(Path(f"/proc/{child.pid}"))
                if child.wait():
                    raise subprocess.CalledProcessError(child.returncode, argv)
                reaped = now()
            finally:
                if child.poll() is None:
                    child.kill()
        output.seek(0)
        text = output.read(1024).strip()
        if argv[-1] == "--current" and text != b"main":
            raise RuntimeError(f"unexpected mode: {text!r}")
        if argv[-1] == "--version" and not text.startswith(b"aerospace CLI client version:"):
            raise RuntimeError(f"unexpected version: {text!r}")
        return dict(start=start, spawned=spawned, ready=ready, reaped=reaped,
                    cpu=cpu, wait=wait, slices=slices, parent_wait=parent_wait)


def worker(cli):
    commands = {"true": ["/usr/bin/true"], "version": [cli, "--version"],
                "ipc": [cli, "list-modes", "--current"]}
    print("ready", flush=True)
    for request in sys.stdin:
        turn, name = request.split()
        print(json.dumps([int(turn), timed(commands[name], os.environ)]), flush=True)


class Probe:
    def __init__(self, helper, pid, env, cli):
        self.helper, self.pid, self.env, self.cli = helper, pid, env, cli
        self.rows = []

    def begin(self, turn):
        self.before = daemon_wait(self.pid)
        self.name = ("solo", "true", "version", "ipc")[turn // 2 % 4]
        if self.name != "solo":
            print(turn, self.name, file=self.helper.stdin, flush=True)

    def switch(self, target):
        self.workspace = timed([self.cli, "workspace", str(target)], self.env)

    def finish(self, turn, target, exit_ms, native_ms, verified_ms):
        after = daemon_wait(self.pid)
        common = self.before.keys() & after.keys()
        wait = sum(after[t] - self.before[t] for t in common)
        w = self.workspace
        row = dict(turn=turn, target=target, name=self.name, workspace=w,
                   exit_ms=exit_ms, native_ms=native_ms, verified_ms=verified_ms,
                   daemon_wait=wait, common_tasks=len(common))
        if self.name != "solo":
            index, c = json.loads(idle.read_reply(self.helper.stdout, 4))
            if index != turn:
                raise RuntimeError("control out of sequence")
            overlap = min(w["ready"], c["ready"]) - max(w["start"], c["start"])
            row.update(control=c, overlap=max(0, overlap))
        self.rows.append(row)


def measure(daemon, env, cli):
    print("Diagnostic only: CLI timings, daemon writes and resources include probe effects",
          flush=True)
    print("available CPUs:", len(os.sched_getaffinity(0)))
    for name in ("sched_schedstats", "task_delayacct"):
        try:
            value = (Path("/proc/sys/kernel") / name).read_text().strip()
        except OSError:
            value = "unknown"
        print(name, value)
    with subprocess.Popen([sys.executable, "-B", __file__, "--worker", cli], env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                          start_new_session=True) as helper:
        probe = Probe(helper, daemon.pid, env, cli)
        try:
            if idle.read_reply(helper.stdout, 5) != "ready":
                raise RuntimeError("control worker failed to start")
            loaded.measure(daemon, env, cli, probe)
        finally:
            helper.stdin.close()
            try:
                status = helper.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(helper.pid, signal.SIGKILL)  # Private helper and its control.
                raise
            finally:
                for row in probe.rows:
                    print(json.dumps(row))
        if status or len(probe.rows) != 400:
            raise RuntimeError("incomplete controls")


if __name__ == "__main__":
    if sys.argv[1:2] == ["--worker"]:
        worker(sys.argv[2])
    else:
        with tempfile.TemporaryDirectory() as directory:
            idle.run(Path(directory), measure)
