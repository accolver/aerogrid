# Headless release measurements ([#32](https://github.com/accolver/aerogrid/issues/32))

Use a quiet Linux host with `/proc`, Python 3.9+ with `os.pidfd_open`, and
the GTK and compositor dependencies from `Containerfile.desktop`. Run from
the repository root, one compositor at a time. Record the revision, host
load, kernel and compositor version with the output.

```sh
cargo build --locked --release --bin aerospaced --bin aerospace
AEROGRID_BUDGETS=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_BUDGETS=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
AEROGRID_BUDGETS=loaded bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_BUDGETS=loaded bash tests/e2e/linux-wayland/run-compositor.sh kde
```

Both modes replace the crash test and use a private bus, temporary home,
software rendering and GTK 3. Preserve failures alongside reruns.

- `1`: two surfaces in one process on a 1280×800 virtual display. Allow
  four minutes plus cleanup.
- `loaded`: map all documents before starting the daemon. Use 15 independent
  GTK editor processes with distinct program names,
  five with four windows and ten with three. Each window has a scrollable,
  editable multiline document. Allow six minutes plus cleanup. This is a
  repeatable 50-window load, not a mix of 15 different application suites.
  The single 8016×800 virtual display leaves exactly 50 horizontal slots
  of 160 pixels after outer gaps. Splitting the inner gaps yields 156-pixel
  edge tiles and 152-pixel interior tiles. The harness checks every pixel
  rectangle against the native work area before measuring. It requires two
  independent matching reports with consistent focus, then checks the
  original native IDs, titles, owning PIDs and logical handles on every
  transition. KWin UUIDs are matched to opaque handles via unique titles.
  Idle CPU and memory are sampled after adoption, before the first switch,
  so the resource evidence survives a later correctness failure. After the
  first matching native report, require a second fresh matching report
  before probing the journal and starting another switch. Only the first
  observation contributes to the upper bound.
- `loaded-live`: run either loaded command above with this value to launch
  all clients concurrently **after** the daemon connects. This preserves the
  startup conditions for [GNOME adoption #127](https://github.com/accolver/aerogrid/issues/127)
  and [KWin focus #126](https://github.com/accolver/aerogrid/issues/126).
  This stress mode advances after one matching native report and journal
  verification, and samples idle after the switches, like the two-window run.
  Both loaded variants require the same exact identities, geometry, focus,
  visibility, journal ownership and performance thresholds.

After two warmup pairs, the runner measures 100 alternating pairs of fresh
`aerospace workspace 2` and `workspace 1` processes. Every switch requires
the original native IDs, PID, visibility, KWin flags, restored frames and
focus, logical workspace, and a same-daemon journal with exactly the original
`(handle, PID)` pairs on hide (two or 50, new generation) or no entries on show
(KWin requires a newer generation; GNOME can reuse the hide generation).
Repeated checks of settled state, including after idle, allow equality.
Numbers are nearest-rank:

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
  `<15,000,000` bytes per memory metric. The two-window run alone cannot
  establish the loaded budget in TDD §12.2.

## Recorded loaded run

[Evidence for 18552be](https://github.com/accolver/aerogrid/issues/32#issuecomment-7780693071)
on a shared Linux 6.18.54 host using Debian 13 compositor packages:

- GNOME Shell 48.7 passed 204 transitions. CLI p95 was 1.505 ms to workspace
  2 and 1.524 ms back. Sampled native upper bounds were 83.908 and 90.374 ms
  p95. Peak sampled private/PSS/RSS was 8836/8870/11080 KiB.
- KWin 6.3.6 failed on the second return: all frames and flags were restored
  and the journal was empty, but focus moved from the rightmost document to
  another window ([#126](https://github.com/accolver/aerogrid/issues/126)).
  No valid latency percentile. Private/PSS/RSS was 9368/9395/11624 KiB
  before idle and 8476/8514/10860 KiB after.

Both recorded zero CPU ticks over 60 seconds at 100 Hz. These are individual
runs, not release sign-off. Post-connect startup remains a separate failure
on GNOME ([#127](https://github.com/accolver/aerogrid/issues/127)).
