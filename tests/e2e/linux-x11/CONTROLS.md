# Correlating loaded X11 CLI latency (#70)

Use the release build and private session prerequisites in [LOADED.md](LOADED.md),
plus Python 3.9+, Linux pidfds and readable `/proc/*/schedstat`. Reserve a
quiet interval for each invocation. Run the ordinary budget test separately:

```sh
dbus-run-session -- python3 -B tests/e2e/linux-x11/loaded.py
dbus-run-session -- python3 -B tests/e2e/linux-x11/loaded_controls.py > controls.log
```

The second command is diagnostic. It retains the loaded population, idle and
read-only samples, alternating 400 CLI and 400 XTEST turns, native checks,
verified journal, native recheck and shutdown assertions. During CLI switches
only, a persistent helper starts at most one fresh control per turn. Each
eight-turn block pairs both directions with each condition (50 per cell):

- `solo`: same instrumentation, no concurrent process.
- `/usr/bin/true`: minimal executable startup and exit.
- `aerospace --version`: the same binary without daemon traffic.
- `aerospace list-modes --current`: read-only IPC to the same loaded daemon.
  This can compete with the switch itself.

Compare individual paired samples, including near misses, in both directions.
Slow local controls or large runnable waits support a scheduling/startup
explanation; slow IPC alone also admits daemon contention. A slow workspace
with fast controls is a candidate for tracing, not a measurement of Brain,
X11 or WAL cost. Never subtract independent percentiles or discard misses.

## Reading the log

`grep '^{' controls.log` extracts one JSON record per verified CLI switch.
Require 400 rows, both 400-turn summaries, successful SIGTERM restoration
and a zero exit code. The same budget failures still fail the run, but
diagnostic timings, writes and resource use are not release sign-off.

- `start`, `spawned`, `ready`, `reaped` are monotonic ns before and after
  `Popen`, at pidfd readiness observation and after collecting child status.
  `ready - start` includes observer wakeup. `spawned - start` includes Python
  overhead and is not time to main. `overlap` is the intersection in ns of
  the two observed start-to-ready intervals, not proof of parallel execution.
  Count zero-overlap pairs separately. No retry or warmup drops.
- `cpu`, `wait`, `slices` are child schedstat runtime (ns), runnable delay
  (ns) and timeslices before reap. `parent_wait` is the launcher thread's
  runnable delay delta around launch through observed readiness. Zero can
  mean unavailable accounting. `daemon_wait` sums wait deltas for surviving
  daemon threads (`common_tasks`) over the **whole switch through recheck**.
  It can exceed elapsed time, misses transient tasks and excludes Xvfb.
- `exit_ms` includes instrumentation, schedstat reads and output collection;
  `native_ms` and `verified_ms` are cumulative from the same outer timer.
  Both launchers use a memory file for stdout, a three-second pidfd deadline
  and independent reaping. Only after native recheck does the harness collect
  the control result. A slow control can therefore extend the gap before the
  next switch. Thread sampling and extra processes also perturb the run.
  The fixed order can align with periodic host activity. An external kill
  of the helper can orphan its current control; let normal teardown run.

Example nearest-rank p95 in ms, pooling directions for each control:

```sh
python3 - controls.log <<'PY'
import json, sys
rows = [json.loads(s) for s in open(sys.argv[1]) if s.startswith("{")]
assert [r["turn"] for r in rows] == list(range(400))
for name in ("solo", "true", "version", "ipc"):
    group = [r for r in rows if r["name"] == name]
    assert len(group) == 100
    print(name, "zero overlap:", sum(r.get("overlap") == 0 for r in group))
    for key in ("workspace", "control") if name != "solo" else ("workspace",):
        samples = [r[key] for r in group]
        print(key, "elapsed", sorted(s["ready"]-s["start"] for s in samples)[94]/1e6,
              "wait", sorted(s["wait"] for s in samples)[94]/1e6)
PY
```

## Shared-host observation (release `323389c`)

Two scheduled, sequential private sessions while other endurance trials ran:
baseline workspace 2/1 exit p95 **1.630/1.660 ms**, read-only 1.256 ms;
diagnostic outer exit p95 **1.694/1.703 ms**. Each passed 400 CLI and 400
XTEST switches with verified journals, native rechecks and 50/50 windows
viewable after SIGTERM. Baseline CLI/XTEST native plus verified journal
p95 was 20.559/19.661 ms; diagnostic 20.617/19.727 ms.

| Condition (100 turns each) | Workspace to pidfd p95 ms | Control to pidfd p95 ms | Workspace runnable wait p95 ms |
| --- | ---: | ---: | ---: |
| Solo | 1.544 | — | 0.003 |
| `/usr/bin/true` | 1.529 | 0.471 | 0.019 |
| `--version` | 1.492 | 1.182 | 0.009 |
| `list-modes --current` | 1.481 | 1.389 | 0.006 |

All 300 paired intervals overlapped. Worst diagnostic outer exit was
2.758 ms (solo). The kernel reported `task_delayacct=0`; `sched_schedstats`
was unavailable. This interval did not reproduce the slow tail in #70.
Repeat during a naturally occurring slow interval or on dedicated hardware
before attributing the original miss to scheduling or workspace work.
