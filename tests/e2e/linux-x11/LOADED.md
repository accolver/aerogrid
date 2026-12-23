# Loaded X11 release probe (#32, #33)

From the workspace root on Linux with Python 3, Xvfb (XTEST, default evdev
keymap), `dbus-run-session` and readable `/proc`:

```sh
cargo build --locked --release --bin aerogrid-daemon --bin aerogrid --example x11-load-client
dbus-run-session -- python3 -B tests/e2e/linux-x11/loaded.py
# Separate instrumented run for Brain and Stage B p99 and XTEST dispatch p95:
AEROGRID_MEASURE_LOADED=1 dbus-run-session -- python3 -B tests/e2e/linux-x11/loaded.py
```

Keep both runs, including failures, with revision, host load and filesystem.
Use the first for resource claims. The second validates setup `1,2,1` and
all 802 hide writes after SIGTERM. Only the 800 measured switches enter the
four origin/direction groups (200 each). See the [shared timing
rules](../linux-wayland/BUDGETS.md#loaded-timing-gates).

For XTEST only, `first_show` starts at the resolved X11 hotkey timestamp
and ends when the coordinator's nonempty show dispatch returns. `final_hide`
uses the same start and includes the WAL gate and authorized hide dispatch
return. Both use integer microseconds from the shared daemon clock origin.
Only `first_show` is gated (rank 190 of 200 per direction, strictly below
16,000 µs). Both returns must still be current. Dispatch return does not
confirm queue acceptance; the native and journal checks below are mandatory.
XTEST exercises server grabs but does not measure physical keyboard input.

Use the default `target/` directory. The launcher uses a fresh bus, temporary
HOME, configuration, socket and recovery file, and Xvfb `-displayfd` at
1920×1080. Run on an otherwise idle host for a release decision. Use
`idle.py` with the same launcher for the empty-desktop control.

15 persistent x11rb processes with distinct WM_CLASS and real `_NET_WM_PID`
own 25 windows on each of two workspaces. Both groups must have appeared in
the checksummed recovery file before sampling. The daemon is left alone for
60 seconds. CPU is process tick delta as a percentage of one core. Zero ticks
means below measurement resolution. The probe samples private KiB, PSS, RSS,
FDs and threads before and after idle and every 100 switches. Both PSS and
RSS are compared with 15,000,000 bytes; these snapshots are not peak RSS.
`/proc/<pid>/io` deltas for `syscw` and `wchar` cover the whole daemon
(including IPC), not just the WAL, and do not measure physical disk writes.

After a 400-process `list-modes --current` control, 400 alternating CLI
switches, then 400 XTEST Alt+digit switches, start
from a verified opposite workspace. Timings are cumulative from before
process launch or sending the fixture request. Percentiles use nearest rank:

- **CLI exit** includes cold launch, IPC and collecting output. Both directions
  count and are gated separately; no discarded warmups or unverified returns.
- **First observed map** includes fixture communication and a pipelined
  observation of all windows. For XTEST this bounds dispatch from above.
  A value over 16 ms cannot establish a dispatch miss on its own.
- **Native** requires all incoming XIDs viewable, all outgoing XIDs unmapped
  and X input focus on an incoming window. Polling shares the X server and
  can perturb the timing. This is neither frame presentation nor an atomic
  snapshot.
- **Native + verified journal** also requires the daemon PID and exact
  post-prune hidden (XID, PID) set, read via the real WAL verifier. This
  includes observer overhead and is not Stage B write time. A separate,
  untimed native snapshot after journal verification must still match.

Timeouts, incorrect state, a nonzero daemon exit or stranded windows after
SIGTERM fail the run. Budget failures (idle CPU, memory, CLI) are reported
after cleanup. This short probe complements the separate 24-hour
`workspace_churn` crash/recovery test. It cannot establish long-term leak
freedom, physical-input latency, Brain transaction time or WAL write p99.

## Release observations

Linux `2c2512c` plus this harness, Debian Xvfb 21.1.16, shared build host.
Initial run before adding the read-only control and write counters:
800/800 switches converged with verified journals, 50/50 windows viewable
after SIGTERM. CLI exit p50/p95/p99 was 4.386/8.938/14.230 ms, **failed**
the 5 ms p95 budget ([#70](https://github.com/accolver/aerogrid/issues/70)).
CLI native p95 was 36.871 ms; XTEST first map and native p95 were 6.006
and 29.240 ms. Zero CPU ticks during loaded idle; max sampled PSS/RSS
6760/9536 KiB. FDs stayed at 16; tasks rose from 15 after idle to 23.

Final harness rerun on the same revision passed all 800 transitions,
including the additional post-journal native check and SIGTERM restoration.
Zero ticks in 60 s; max sampled private/PSS/RSS 5992/6471/9176 KiB;
16 FDs throughout, tasks 15 after idle and 22 at finish. Mean daemon bytes
written per switch: CLI 249463, XTEST 249591.

| Measurement (ms) | p50 | p95 | p99 |
| --- | ---: | ---: | ---: |
| Loaded list-modes | 0.936 | 1.058 | 1.105 |
| CLI workspace 2 exit | 1.318 | 1.694 | 2.263 |
| CLI workspace 1 exit | 1.325 | 1.632 | 2.583 |
| CLI first observed map | 2.991 | 3.720 | 4.605 |
| CLI native | 19.920 | 20.925 | 22.964 |
| CLI native + verified journal | 20.021 | 21.007 | 23.248 |
| XTEST first observed map | 1.990 | 4.631 | 8.501 |
| XTEST native | 21.935 | 29.873 | 34.933 |
| XTEST native + verified journal | 22.641 | 30.392 | 35.051 |

The subsequent empty-desktop control also had zero idle ticks but
list-modes and workspace 2 p95 were 6.527 and 8.280 ms. `idle.py` gates
only idle CPU and private memory. Shared-host variability prevents using
one passing sample as performance sign-off.

The gap between first map and convergence warrants profiling
`handle_show_and_move` and `handle_hide_and_focus` in the X11 backend:
`WindowGrab::verified`, `set_visibility` and `map_and_verify` issue
synchronous requests for each window. Separately, check the cost of
`PlanCoordinator::confirm_show`: each verified show can serialize and
atomically replace the remaining journal under the stage lock. Compare
batched receipts with identical lifetime/generation checks. Neither
mechanism is established as the cause of CLI latency by these timings.

### #70 follow-up at `cbe7b99`

Same binaries and Xvfb, quieter interval. The unmodified command above
passed: workspace 2 exit p95 1.635 ms, workspace 1 1.601 ms, list-modes
1.487 ms, CLI native 20.611 ms, XTEST first map 2.210 ms and native
19.506 ms. All 800 switches and SIGTERM restoration passed. No change to
thresholds. The host was shared with the independent endurance trial.

To separate startup from IPC, a temporary diagnostic repeated 100-switch
blocks on another 50-window session. It timed `Popen` through Linux pidfd
readiness, read child `/proc/<pid>/schedstat` before reaping and checked
native maps, focus and hidden journal entries between switches. Every
tenth iteration sampled `/proc/*/comm` for rustc, linkers and C/C++
compilers. No such processes were observed during the first three blocks;
this sampling cannot rule out other contention.

| p95 in ms, 100 fresh processes per cell | Workspace only | Interleaved controls | Workspace only |
| --- | ---: | ---: | ---: |
| `/usr/bin/true` | — | 0.489 | — |
| `aerogrid --version` (no IPC) | — | 1.164 | — |
| `aerogrid list-modes --current` | — | 1.231 | — |
| `aerogrid workspace 2/1` | 1.378 | 1.242 | 1.438 |
| Workspace child runnable wait | 0.000 | 0.011 | 0.003 |

No workspace process exceeded 5 ms in those 300 switches. The no-IPC
control accounts for most of the elapsed time in the interleaved block.
The earlier empty-session miss and these results do not isolate a loaded
workspace regression. A future slow run needs simultaneous scheduler and
startup controls before attributing it to daemon work. No production
optimization was justified.
