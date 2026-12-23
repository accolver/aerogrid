# Wayland endurance trial ([#33](https://github.com/accolver/aerogrid/issues/33))

Use an isolated, disposable Linux user or VM with the dependencies in
`Containerfile.desktop`, Python 3.9+, and readable `/proc` (including
`smaps_rollup` for both processes). Use a dedicated checkout with no concurrent
builds, updates, suspend, or unrelated load. Run **one compositor at a time**.
The runner sets up a private home, XDG directories, bus and software-rendered
headless display. Never invoke its internal `--private-session` step directly.

```bash
cargo build --locked --release --bin aerogrid-daemon --bin aerogrid
python3 -B -m unittest discover -s tests/e2e -p 'test_wayland_soak.py'
AEROGRID_WAYLAND_SOAK_SECONDS=6 bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_WAYLAND_SOAK_SECONDS=6 bash tests/e2e/linux-wayland/run-compositor.sh kde
```

For the full trial replace `6` with `86400` (range 1–86400). Leave all other
fixture and benchmark options unset. Allow the requested duration plus at
least five minutes for startup, recovery and cleanup. Save stdout, stderr,
exit status, commit, kernel, compositor versions and host load. Keep failed
attempts with their reruns; the private directory is retained on failure.

For private KWin failure diagnosis (#290), prefix the KDE soak command with
`AEROGRID_KWIN_WAL_TIMINGS=1`. This is a separate diagnostic run, incompatible
with loaded measurements. It adds no CLI requests during successful churn.
On failure, `run/failure.json` preserves the last evaluated failing native
sample (`last_soak_native`, when available) separately from the later
pre-query observation and journal. Only this sanitized projection is copied
to an existing `AEROGRID_DIAGNOSTICS` directory. Keep raw files private.

Read `kwin_wal.attempts` oldest first (six submissions, first eight targets
each). Match the same daemon and WAL sequence, then check `verdict`, `current`,
`authorized`, dispatch entry (`dispatch_us`), actual `delivery.seq` and per-target `inserted`, first poll offer,
ACK and target receipts separately. A successful `published` result timestamp
marks rename **return**, not when the file became visible. A deadline stands
even if the writer later returns successfully. Offsets are microseconds from
each submission, except `submitted_us` relative to the first retained attempt.
An epoch mismatch breaks attribution. Null, ambiguous, busy or unavailable
evidence cannot establish delivery. Neither ACK nor receipt proves convergence;
the five-second native observer deadline remains authoritative.

Each complete `2 → 1` pair checks the subscription stream, logical handles,
native IDs, owners, exact frames, focus, visibility and KWin flags, plus
the same daemon's advancing hide journal and completed prune. KWin must
advance the generation again on show; GNOME may prune in place. A second
fresh observation checks for regression. Only churn counts toward monotonic
duration. `SOAK` lines record baseline, minute and final samples of private
memory, PSS, RSS, descriptors and threads. Compare trends across the whole
run; passing recovery alone does not establish absence of leaks. The harness
streams events without a history file and bounds the compositor log to 1 MiB
plus a rotation record. The native observer samples at 100 ms, so short
transients between observations can escape detection.

After churn the runner hides both originals again and starts a distinct GTK
control on workspace 2. A pass requires SIGKILL, fresh observations of both
originals restored by the compositor and preservation of the visible control.
The Wayland bridge does not remove the daemon's journal after SIGKILL.
