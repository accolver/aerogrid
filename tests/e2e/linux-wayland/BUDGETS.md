# Headless release measurements ([#32](https://github.com/accolver/aerogrid/issues/32))

Use a quiet Linux host with `/proc`, Python 3.9+ with `os.pidfd_open`, and
the GTK and compositor dependencies from `Containerfile.desktop`. Run from
the repository root, one compositor at a time. Record the revision, host
load, kernel and compositor version with the output.

```sh
cargo build --locked --release --bin aerospaced --bin aerospace
AEROGRID_BUDGETS=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_BUDGETS=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
```

The private bus, temporary home, software rendering and single 1280×800
virtual display are the same as in the default runner. This mode replaces
the crash test and requires the default two-window GTK fixture. Allow four
minutes per session plus cleanup. Preserve failures alongside reruns.

After two warmup pairs, the runner measures 100 alternating pairs of fresh
`aerospace workspace 2` and `workspace 1` processes. Every switch requires
the original native IDs, PID, visibility, KWin flags, restored frames and
focus, logical workspace, and a same-daemon journal with exactly the
two minimized handles on hide (new generation) or no entries on show
(pruning can reuse that generation). Numbers are nearest-rank:

- **CLI** starts before spawn and ends after successful exit, including
  scheduler and pidfd wait overhead. `/bin/true` uses the same path as a
  control. Both timed commands omit `LD_LIBRARY_PATH` so locally extracted
  compositor libraries do not affect executable lookup. No percentiles
  are subtracted. Both directions must stay below
  5 ms p95.
- **Sampled native upper bound** runs from the same start to receipt of the
  matching compositor report. The independent observers sample every 100 ms;
  the reader polls at 5 ms and reports read/parse overhead separately.
  This includes sampling phase, scheduling and CLI wait. Logical queries,
  journal validation and memory probes follow the observation. These data
  do not measure hotkey dispatch, Brain transactions or WAL write latency.
- **Daemon only:** maximum sampled private, PSS and RSS from `smaps_rollup`,
  and 60 seconds without CLI traffic using process `utime + stime` divided
  by `SC_CLK_TCK` and actual monotonic elapsed time. Observers stay active.
  At 100 Hz one tick represents about 0.017% of one CPU; zero ticks does
  not establish zero CPU use. The smoke thresholds are `<0.1%` idle and
  `<15,000,000` bytes per memory metric. Passing this small fixture does
  not certify the 50-window, 15-application workload in TDD §12.2.
