# Wayland endurance trial ([#33](https://github.com/accolver/aerogrid/issues/33))

Use an isolated, disposable Linux user or VM with the dependencies in
`Containerfile.desktop`, Python 3.9+, and readable `/proc` (including
`smaps_rollup` for both processes). Use a dedicated checkout with no concurrent
builds, updates, suspend, or unrelated load. Run **one compositor at a time**.
The runner sets up a private home, XDG directories, bus and software-rendered
headless display. Never invoke its internal `--private-session` step directly.

```bash
cargo build --locked --release --bin aerospaced --bin aerospace
python3 -B -m unittest discover -s tests/e2e -p 'test_wayland_soak.py'
AEROGRID_WAYLAND_SOAK_SECONDS=6 bash tests/e2e/linux-wayland/run-compositor.sh gnome
AEROGRID_WAYLAND_SOAK_SECONDS=6 bash tests/e2e/linux-wayland/run-compositor.sh kde
```

For the full trial replace `6` with `86400` (range 1–86400). Leave all other
fixture and benchmark options unset. Allow the requested duration plus at
least five minutes for startup, recovery and cleanup. Save stdout, stderr,
exit status, commit, kernel, compositor versions and host load. Keep failed
attempts with their reruns; the private directory is retained on failure.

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
