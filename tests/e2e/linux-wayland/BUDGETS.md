# Headless release measurements ([#32](https://github.com/accolver/aerogrid/issues/32))

Use a quiet Linux host with `/proc`, Python 3.9+ with `os.pidfd_open`, and
the GTK and compositor dependencies from `Containerfile.desktop`. Run from
the repository root, one compositor at a time. Record the revision, host
load, kernel and compositor version with the output.

```sh
cargo build --locked --release --bin aerogrid-daemon --bin aerogrid
AEROGRID_BUDGETS=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_BUDGETS=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
AEROGRID_BUDGETS=loaded bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_BUDGETS=loaded bash tests/e2e/linux-wayland/run-compositor.sh kde
```

### Loaded timing gates

Run separately with the same binaries and record the filesystem too:

```sh
AEROGRID_MEASURE_LOADED=1 AEROGRID_BUDGETS=loaded bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_MEASURE_LOADED=1 AEROGRID_BUDGETS=loaded bash tests/e2e/linux-wayland/run-compositor.sh kde
python3 -B -m unittest discover -s tests/e2e -p test_loaded_timings.py
```

For matched uninstrumented controls set `AEROGRID_GNOME_TRACE=0` and omit
`AEROGRID_MEASURE_LOADED`. Use controls for resource claims. The instrumented
runner disables competing traces and passes a fresh private file path only
to the daemon. It validates setup and both warmup pairs before scoring 100
switches per direction and 100 hide writes to workspace 2. No WAL percentile
applies to restores. `loaded-live` is a different workload.

On both Linux probes, `misses` counts samples at or above the limit. The
nearest-rank p99 must be below 500000 ns (Brain) and 200000 ns (Stage B).
Require a clean harness exit, including native and journal checks. On failure
the runner sends summaries to stderr and, for a readable current-run export,
prints a private diagnostics filename with write outcomes and durations,
including late or rejected writes. Set `AEROGRID_DIAGNOSTICS` to an existing
directory (default `/diagnostics` if present, else system temp). Keep these with the run
log; never treat this list as a passing sample. See TDD §12.2 for intervals.

### GNOME loaded native chords

Run this pair separately, with the same release binaries and no other scenario
flags. Use the private runner below, never a logged-in Shell. Allow eight
minutes plus cleanup **per run**. Save both outputs, including failures.

```sh
AEROGRID_BUDGETS=loaded AEROGRID_GNOME_LOADED_CHORDS=1 AEROGRID_MEASURE_LOADED=0 \
  bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_BUDGETS=loaded AEROGRID_GNOME_LOADED_CHORDS=1 AEROGRID_MEASURE_LOADED=1 \
  bash tests/e2e/linux-wayland/run-compositor.sh gnome
```

Both runs disable competing traces and append 100 Alt+2, Alt+1 pairs to the
existing IPC schedule. The private Shell observer injects one Clutter chord
at a time. Two fresh matching native frames, journal and logical checks are
required before advancing. The first matching frame gives a sampled upper
bound; neither the 100 ms observer cadence nor the second settling frame is a
daemon latency measurement. Compare these external observations and CLI
timings across runs. Use the first run for resource claims.

The measured run requires 405 transactions, 202 Phase 1 writes including
warmups and 200 accepted dispatch returns in its private v2 export. From
daemon hotkey ingress, Alt+2 includes the WAL gate through hide acceptance;
Alt+1 ends at show acceptance before focus and pruning. Neither plan mixes
shows and hides, so neither takes the arrival barrier. Each direction must
have 100 samples with nearest-rank p95 strictly below 16,000 µs. This interval
excludes physical input and Shell-to-daemon delivery. Keep Brain and WAL
populations separate by input source. Require both runs to exit cleanly and
verify native restoration, journal removal and accelerator release.

### KWin registered service dispatch

Use a disposable virtual Plasma 6 session with Python Gio and the same locked
release binaries for both runs. From a clean checkout, record the revision
and keep the hashes and complete logs. Allow eight minutes plus cleanup per
run. Do not combine this selector with other scenarios.

```sh
dbus-run-session -- /usr/bin/python3 -B tests/e2e/linux-wayland/kwin-service-bus.py
git rev-parse HEAD
sha256sum target/release/aerogrid-daemon target/release/aerogrid
AEROGRID_BUDGETS=loaded AEROGRID_KWIN_LOADED_SERVICE=1 AEROGRID_MEASURE_LOADED=0 \
  bash tests/e2e/linux-wayland/run-compositor.sh kde
AEROGRID_BUDGETS=loaded AEROGRID_KWIN_LOADED_SERVICE=1 AEROGRID_MEASURE_LOADED=1 \
  bash tests/e2e/linux-wayland/run-compositor.sh kde
sha256sum target/release/aerogrid-daemon target/release/aerogrid
```

The runner verifies the private KWin and KGlobalAccel owners and both Alt
registrations. After the loaded IPC schedule it invokes the registered
workspace 2 and 1 actions by name for 100 pairs. Each switch needs two fresh
matching native reports and the correct journal. The first hide writes
generation 2. For a hide at H the show packet reuses H, but the empty journal
must settle at H+50 and the next hide at H+51. The final empty journal is
generation 10,303. The pre-receipt control at `3200705` is historical only.
Both actions must be released immediately on daemon exit; an empty component
may remain. Use the control for resource claims.

The measured run requires 405 transactions, 202 Phase 1 hide writes and
200 service dispatch returns. Each hide, including warmups, requires 50 distinct
receipt-authorized journal publications (10,100 total). The interval starts at resolved daemon hotkey
ingress, includes the WAL wait for hides, and stops at backend call return.
Each direction requires 100 samples and nearest-rank p95 **below 16,000 µs**.
`invokeShortcut` bypasses key matching. This interval does not measure
physical input, inbound D-Bus delivery, queue acceptance or rendering.
Keep failures with the matched pair; a retry cannot replace a missing sample.

### Fixture modes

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
`aerogrid workspace 2` and `workspace 1` processes. Every switch requires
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
