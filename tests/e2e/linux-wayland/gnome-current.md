# GNOME 51 headless validation

[GNOME 51 validation](../../../.github/workflows/gnome-current.yml) runs
separately from the GNOME 46 and 48 jobs. The bridge declares Shell 46–51.
This job selects the latest supported major from a released distribution:
[Ubuntu 26.10](https://archive.ubuntu.com/ubuntu/dists/stonking/InRelease).
The base image is pinned by digest; APT accepts distribution updates. Each
run prints the installed Shell and Mutter packages and requires Shell 51.x.

From the repository root on x86-64 Linux, as a non-root Docker user:

```bash
cargo build --locked --bin aerogrid-daemon --bin aerogrid
docker build --build-arg FIXTURE_UID="$(id -u)" -t aerogrid-gnome51 - \
  < tests/e2e/linux-wayland/Containerfile.gnome-current
```

Run this block once with `gestures=0` and once with `gestures=1`:

```bash
gestures=0
diagnostics=$(mktemp -d)
docker run --rm --network none --cap-drop ALL --security-opt no-new-privileges \
  -e AEROGRID_GESTURES="$gestures" \
  -v "$diagnostics:/diagnostics" \
  -v "$PWD/tests/e2e:/workspace/tests/e2e:ro" \
  -v "$PWD/target/debug/aerogrid-daemon:/workspace/target/debug/aerogrid-daemon:ro" \
  -v "$PWD/target/debug/aerogrid:/workspace/target/debug/aerogrid:ro" \
  aerogrid-gnome51
```

- [#31](https://github.com/accolver/aerogrid/issues/31): GTK adoption and
  exact layout, focus, workspace hiding, bridge disable/reload and restoration
  after daemon `SIGKILL`.
- [#42](https://github.com/accolver/aerogrid/issues/42): Clutter virtual
  pointer and keyboard on a new headless seat, GTK title-bar moves and edge
  resize, Escape and mid-grab disable. Physical devices remain untested.

The workflow runs both scenarios even if one fails. Check the per-scenario
diagnostics artifact on failure. Never mount a host display or session bus.

## Local evidence on production base `829997c`

On a Debian 13 x86-64 host, the private test used Ubuntu release packages
`gnome-shell 51.0-2ubuntu3`, `libmutter-51-0 51.0-1ubuntu3` and Mesa
`26.2.4-1ubuntu1` extracted without installation. Package hashes matched
the signed Stonking index. GTK 3, Python and D-Bus came from Debian.
This was a native compositor run, not a build of the hosted Docker image.

The first extraction lacked matching Mesa drivers and failed during EGL
startup. With the matching software renderer, both GTK windows tiled with
8px gaps, changed focus, returned on disable, hid again after reload, and
recovered their original frames after `SIGKILL`.

Two gesture runs initially stopped at `(322,0)` instead of `(322,60)` on
the first move from `(0,0)`. Moving horizontally out of the corner first
allowed all six cases to pass. Plain drag swapped tiles; Escape and disable
kept both tiled. Alt resize produced widths 548 and 708. Early and held
Alt drops both floated the moved window at `[490,80,628,752]` with its
peer at `[8,40,1264,752]`. Both native IDs remained unminimized.
