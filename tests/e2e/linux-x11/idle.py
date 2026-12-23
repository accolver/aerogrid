"""Release X11 idle gate. Run via dbus-run-session; no desktop is needed."""

import math
import os
from pathlib import Path
import select
import subprocess
import tempfile
import time


def read_reply(pipe, timeout):
    """Read one bounded line; each request has exactly one response."""
    deadline = time.monotonic() + timeout
    data = bytearray()
    while len(data) < 65536:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([pipe], [], [], remaining)[0]:
            raise TimeoutError("fixture response timeout")
        chunk = os.read(pipe.fileno(), 4096)
        if not chunk:
            raise EOFError("fixture closed before completing response")
        data.extend(chunk)
        if data.endswith(b"\n"):
            return data.decode().strip()
    raise RuntimeError("oversized fixture response")


def sample(pid):
    proc = Path("/proc") / str(pid)
    ticks = sum(map(int, (proc / "stat").read_text().split()[13:15]))
    private = sum(int(line.split()[1]) for line in
                  (proc / "smaps_rollup").read_text().splitlines()
                  if line.startswith("Private_"))
    schedules = {}
    for task in (proc / "task").iterdir():
        try:
            schedules[task.name] = int((task / "schedstat").read_text().split()[2])
        except FileNotFoundError:
            continue
    return ticks, private, len(list((proc / "fd").iterdir())), schedules


def ready(daemon, env, cli):
    def query(*args):
        return subprocess.run([cli, *args], env=env, capture_output=True,
                              text=True, timeout=3, check=True).stdout.strip()

    deadline = time.monotonic() + 5
    while daemon.poll() is None and time.monotonic() < deadline:
        try:
            if query("list-modes", "--current") == "main":
                break
        except subprocess.CalledProcessError:
            continue
    else:
        raise RuntimeError("private X11 daemon did not become ready")
    if query("config", "--config-path") != str(Path(env["HOME"]) / ".aerogrid.toml"):
        raise RuntimeError("unexpected configuration source")
    return query


def measure(daemon, env, cli):
    query = ready(daemon, env, cli)

    for args in [("list-modes", "--current"), ("workspace", "2")]:
        samples = []
        for _ in range(300):
            start = time.perf_counter_ns()
            query(*args)
            samples.append((time.perf_counter_ns() - start) / 1e6)
            if args[0] == "workspace":
                query("workspace", "1")
        samples.sort()
        print(args, "ms p50/p95/p99", [samples[math.ceil(len(samples) * q) - 1]
                                      for q in (0.50, 0.95, 0.99)], flush=True)

    ticks, private, fds, before = sample(daemon.pid)
    start = time.monotonic()
    try:
        daemon.wait(timeout=60)
    except subprocess.TimeoutExpired:
        pass
    else:
        raise RuntimeError("daemon exited during idle sample")
    elapsed = time.monotonic() - start
    final, memory, descriptors, after = sample(daemon.pid)
    cpu = 100 * (final - ticks) / os.sysconf("SC_CLK_TCK") / elapsed
    runs = sum(after[t] - before[t] for t in before.keys() & after.keys())
    print(f"idle CPU {cpu:.4f}%, private KiB {private}->{memory}, "
          f"FDs {fds}->{descriptors}, tasks {len(before)}->{len(after)}, "
          f"surviving thread schedules/s {runs / elapsed:.2f}")
    if cpu >= 0.1 or memory * 1024 >= 15_000_000:
        raise RuntimeError("idle CPU or memory exceeds TDD §12 budget")


def run(home, benchmark=measure, *, probe=None):
    binaries = Path(__file__).resolve().parents[3] / "target/release"
    env = dict(PATH="/usr/bin:/bin", HOME=str(home), XDG_RUNTIME_DIR=str(home),
               DBUS_SESSION_BUS_ADDRESS=os.environ["DBUS_SESSION_BUS_ADDRESS"],
               AEROGRID_SOCKET=str(home / "run/s.sock"))
    (home / ".aerogrid.toml").write_text(
        "config-version = 2\n[mode.main.binding]\nalt-1='workspace 1'\n"
        "alt-2='workspace 2'\ncmd-h=[]\n")
    with subprocess.Popen(["Xvfb", "-displayfd", "1", "-screen", "0",
                           "1920x1080x24", "-nolisten", "tcp", "-noreset"],
                          env=env, stdout=subprocess.PIPE, text=True) as display:
        try:
            number = read_reply(display.stdout, 5)
            if not number.isdigit():
                raise RuntimeError("private Xvfb failed")
            env["DISPLAY"] = ":" + number
            with subprocess.Popen([binaries / "aerogrid-daemon", "--backend", "x11",
                                   "--socket", env["AEROGRID_SOCKET"], "--wal-path",
                                   home / "state/recovery.json"],
                                  env=dict(env, **probe.env) if probe else env) as daemon:
                try:
                    benchmark(daemon, env, binaries / "aerogrid")
                finally:
                    try:
                        daemon.terminate()
                        try:
                            status = daemon.wait(timeout=6)
                        except subprocess.TimeoutExpired:
                            daemon.kill()
                            daemon.wait(timeout=5)
                            raise
                        if status:
                            raise RuntimeError(f"daemon exit {status}")
                    finally:
                        if probe:
                            probe.finish(daemon.pid)
        finally:
            display.terminate()
            try:
                display.wait(timeout=5)
            except subprocess.TimeoutExpired:
                display.kill()
                raise


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory))
