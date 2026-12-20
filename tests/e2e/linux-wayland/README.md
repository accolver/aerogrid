# Linux Wayland L5 Verification Harness (`GNOME 46–51` & `KDE Plasma 6`)

This directory provides reproducible headless verification for `aero-backend-linux-wayland` and both compositor bridges (`bridges/gnome-shell/` and `bridges/kwin-plasma6/`):

1. **Live `dbus-run-session` Integration Suite** (runs anywhere `dbus-daemon` is installed — including CI and lightweight Linux containers):
   ```bash
   dbus-run-session -- cargo test -p aero-backend-linux-wayland --test dbus_integration
   ```
   Exercises real `zbus` Session D-Bus connections:
   - Bounded `<= 1 s` compositor auto-detection (`org.gnome.Shell` / `org.kde.KWin`).
   - GNOME UDS bridge (`gnome-bridge.sock` `0700`/`0600` + `peer_cred` + fresh `GetConnectionUnixProcessID` PID auth + `Hello` -> `BridgeReconnected` + `ShowAndMove` / `HideAndFocus` + `org.gnome.Shell` `/org/aerospace_rs/GnomeBridge` `RecoverWindows()`).
   - KDE `org.aerospace_rs.KWinBridge` (`PollCommands(s)->s` + `PushEventBatch(s)->b` + `&self` concurrent supersession + D-Bus PID rejection of unauthorized callers + `recover_kde_via_kwin_scripting`).
   - KDE `org.kde.kglobalaccel` registrar asserting 4-int `[combo, 0, 0, 0]` arrays, flag `0x6`, bare-key refusal, conflict warning detection, and 3-step `getComponent -> shortcutNames -> serialized unregister -> cleanUp`.
   - Direct pure-`zbus` `org.kde.StatusNotifierItem` (`IconPixmap` big-endian ARGB32, `NameOwnerChanged` watcher re-registration) + `com.canonical.dbusmenu` (`GetLayout` + `Event("clicked")` -> `TrayAction`).
   - Session `org.gnome.ScreenSaver` & `org.freedesktop.ScreenSaver` `ActiveChanged(bool)` lock watcher deduplication.

2. **GNOME Bridge Pure JS Unit & Syntax Tests**:
   ```bash
   node --check bridges/gnome-shell/protocol.js bridges/gnome-shell/compat.js bridges/gnome-shell/extension.js
   node --test bridges/gnome-shell/test/protocol_and_compat.test.mjs
   ```

3. **Live GNOME Shell** (Ubuntu 24.04 and Debian 13 in `.github/workflows/desktop.yml`):
   ```bash
   cargo build --locked --bin aerospaced --bin aerospace
   bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_GESTURES=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MINIMIZE_REFRESH=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_TOOLKIT=qt bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MIXED=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MIXED=occupied bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MIXED=pending bash tests/e2e/linux-wayland/run-compositor.sh gnome
   ```
   Requires GNOME Shell, Mesa software rendering, D-Bus, Python GI and GTK 3.
   The Qt run requires `python3-pyqt6` and `qt6-wayland` on either compositor.
   The runner starts its own headless Shell, user data directories and session
   bus. It installs the production bridge using the daemon installer. A second,
   test-only extension reports Mutter frames, focus and minimized state.
   Each invocation creates two native top levels in one fixture process.
   Missing prerequisites or a bridge that fails to load fail the test.

   `AEROGRID_GESTURES=1` runs a separate single-output GTK 3 scenario for
   [#42](https://github.com/accolver/aerogrid/issues/42). The disposable
   observer drives Clutter virtual devices in the new headless Shell only.
   GTK handles Button1 on its own header bar. The observer records Mutter's
   move grabs, modifier masks, native IDs and frames independently of the
   installed bridge. Check the printed frame pairs and CLI layouts for plain
   swap, Alt+Escape, disabling mid-grab, Alt edge resize, and Alt moves
   with the modifier held through release or released early.
   This exercises compositor input routing, not physical devices, kernel
   input drivers or the user's desktop shortcut configuration.

   Local evidence (production base `b0a141b`, extracted GNOME Shell 46.0
   and 48.7, virtual 1280×800): the left frame `[8,40,628,752]` moved to
   `[490,80,628,752]`. Plain drop swapped the two tiles; Escape returned
   the original frame at grab end. Disabling the bridge left the grab active
   until release, then re-enabling restored both tiles. Alt resize changed
   widths to 548 and 708 with the 8px gap intact. After balancing, both
   early and held Alt drops left the moved window floating at the drop frame
   and its peer at `[8,40,1264,752]`. Both native IDs remained unminimized.
   Physical input and current-stable Shell verification remain open in #42.

   `AEROGRID_MINIMIZE_REFRESH=1` injects signal loss into the disposable
   extension copy only. The observer minimizes and restores a real fixture.
   Each lost delta is replaced by a same-stream Hello. Check the peer's
   expanded frame, the restored split, and both workspace-owned hides across
   a third Hello before the normal reload and crash recovery checks (#89).

   On GNOME failure after fixture launch, inspect `failure.json` in the private
   runtime directory or the uploaded diagnostics. Unlike `frames.json`, this
   captures fixture IDs, geometry, focus, visibility and journal evidence before
   cleanup. Compare `native.seq` with `shown_seq` and `journal.wal_seq` with
   `after_wal_seq` (the pre-hide WAL baseline). An unchanged journal differs
   from a newer empty journal or a fresh journal with two entries but visible
   clients. `logical` and `focused_workspace` come from bounded CLI queries
   **after** the failure. Those queries can trigger another layout transaction;
   `after_queries` is for comparison only. Missing or unreadable sources are
   reported separately. No diagnostic observation can satisfy a test assertion.

   For GTK gestures (#139), `gesture.expected` identifies the pending native
   window, aim point and command serial before button-down. `gesture.probes`
   keeps the last eight distinct observer ticks read while aiming, including
   stale serials and ticks without two distinct fixture IDs (`fixture_valid`
   is false). Compare the reactive `hit` and raw window `owner` with
   `target`, which also requires normal Shell mode and a hidden overview.
   `native.input` is a separate pre-query sample. Never infer the failed
   pick from `frames.json` after cleanup. Replay the diagnostic checks with
   `python3 -B tests/e2e/test_gnome_failure.py`.

4. **Live KWin Plasma 6** (Debian 13, virtual framebuffer):
   ```bash
   cargo build --locked --bin aerospaced --bin aerospace
   bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_TOOLKIT=qt bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_EXISTING=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_MID_SHOW=before bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_MID_SHOW=live bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_REPLACEMENT=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_MID_SHOW=partial bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_MID_SHOW=partial-before bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_MID_SHOW=no-receipt bash tests/e2e/linux-wayland/run-compositor.sh kde
   ```
   Use `Containerfile.desktop` (`--target kde` or `--target gnome48`) and the
   read-only mounts in [desktop.yml](../../../.github/workflows/desktop.yml)
   on hosts without these compositors.
   An independent QML observer records KWin UUIDs, geometry, minimized state
   and taskbar/switcher/pager flags. The test matches the daemon's integer
   handles by fixture PID and distinct caption, then checks that the same
   UUIDs regain their original frames and flags after daemon death. The `existing`
   scenario maps both windows before enabling the bridge via KWin reconfigure,
   exercising startup enumeration separately from `windowAdded`.

   The `before` and `live` GTK mid-show runs (#35) move one tile to workspace 2
   and issue `enable off`. Only the private installed QML withholds the owned
   `ShowAndMove` before native restore while acknowledging poll delivery.
   `before` requires `cc` and preloads a test rename barrier in the child daemon:
   if reached, the closed candidate and original single-entry WAL must both
   survive SIGKILL (`pre-rename`). `live` uses the unmodified writer and checks
   for a replacement inode with a newer sequence (`post-rename`). An empty
   published WAL before native restore fails even if disconnect recovery succeeds
   (#177). If no write occurs within two seconds of observing the withheld show,
   both modes require the original inode and bytes through recovery. This
   `no-rename` result verifies retention, not a rename boundary. Both require
   the actual disconnect timer to restore one target, exact original skip flags,
   unchanged hidden frame and no native changes to the expanded visible control.
   The rename barrier is a fault injection, not proof of normal WAL retention.

   The replacement crash run (#35) unloads the script with one hidden tile.
   After native release, the new script re-hides it. The disposable QML holds
   the queued `WindowHidden` and the next poll ACK until daemon death. Only
   then does it resume polling to exercise normal disconnect recovery. The
   observer checks both releases and uninterrupted expanded sibling visibility.
   The fresh single-entry WAL is verified at the held cut and through recovery;
   this run does not measure publication order relative to the native hide.

   `partial` focuses fixture 0, switches to empty workspace 2 to hide both
   tiles, then returns to 1. The installed bridge withholds fixture 1's owned shows.
   Fixture 0 must restore normally and send its matching `FrameApplied` in an
   accepted numbered batch. The test kills the daemon **after publication** of
   a newer WAL inode containing only fixture 1's original entry. `no-receipt`
   strips only `restored_hide`, requires the geometry-only batch to be accepted, and requires
   both entries to survive a two-second observation window despite the native
   show. Neither mode interposes on rename. Both verify the disconnect timer
   restores only fixture 1 and preserves the published bytes and visible tile.

   `partial-before` repeats the accepted-receipt case with the private `cc`
   rename barrier. It requires a closed one-entry temporary file at the next
   WAL sequence and kills the daemon **before replacement**. Both that candidate
   and the still-published two-entry original must retain their inodes and bytes
   through disconnect recovery. A missing rename or unrelated write fails the run.

   The standard runs replace the installed script while workspace 1 is hidden.
   The private compositor must report the script unloaded, restore both
   original frames and skip flags, then load the script and automatically
   hide the same UUIDs under a newer journal sequence on the same daemon.
   A round trip to workspace 1 checks native focus, journal pruning and
   a fresh hide before the separate SIGKILL recovery check.

   For [#134](https://github.com/accolver/aerogrid/issues/134), repeat the Qt
   command in fresh sessions without adding delays or extra CLI queries.
   If a lifecycle assertion fails after fixture launch, `failure.json` is
   published in the private runtime directory before diagnostic CLI requests.
   The runner copies it to the mounted diagnostics directory on failure.
   Inspect `last_rehide_probe` first when present: these are the native and
   journal observations from the actual re-hide check. Compare `native.seq`
   to `shown_seq` and `journal.wal_seq` to `after_wal_seq`. Both must advance.
   Check the original UUIDs and adopted handles (`null` for an unknown UUID),
   minimize state, taskbar/switcher/pager flags, same-daemon ownership and
   both fixture journal handles. Top-level `native` and `journal` are separate
   failure-time samples. `logical`, `focused_workspace` and `after_queries`
   are later diagnostics only: even read-only requests may trigger layout.
   Sources and CLI responses are limited to 64 KiB each, with a one-second
   deadline per CLI request. Run the offline checks with
   `python3 -B tests/e2e/test_kwin_failure.py`.

5. **Protocol suite in a container (`Containerfile`)**:
   ```bash
   podman build -t aerogrid-wayland-e2e -f tests/e2e/linux-wayland/Containerfile .
   podman run --rm aerogrid-wayland-e2e
   ```

## Native lifecycle evidence

The two native clients must tile with 8 logical pixel gaps. The runner transfers
focus to the other tile and compares the CLI's native handle with Mutter's
focus window or KWin's active UUID. It checks a fresh subscription event on
each workspace switch, both minimized windows against their WAL entries, and
the original frames, focus and flags on return. A second hide must advance
the WAL sequence before `SIGKILL`. Only the compositor observer can establish
that both original windows recovered after the daemon exited.

On GNOME the runner also disables the production extension while windows are
hidden, verifies its D-Bus interface disappears and both frames return, then
enables it and requires the same daemon to hide the pair again. The test
observer remains enabled. This exercises bridge reload, not screen lock.

The Debian GNOME GTK job requests 1280×800 at 1× and 2560×1600 at 2×.
It uses temporary Mutter configurations addressed to the verified private
Shell process. In `AEROGRID_MIXED=1` the pair stays on the primary while the second output is
enabled and disabled. Recovery runs with that output disabled, followed by
re-enabling it after daemon death.

`AEROGRID_MIXED=occupied` moves the unfocused window to the 2× output.
It switches primary from 1× to 2× and back without changing logical origins.
For each primary, two fresh compositor observations must agree with the
daemon's monitor and window assignments, including exact 8-point outer gaps
inside each current work area. Disabling the occupied 2× output must move
its workspace to the survivor, hide and journal only that window, and leave
the visible control in place. After `SIGKILL`, both original native IDs must
be unminimized and fully on-screen before and after re-enabling the output.

`AEROGRID_MIXED=pending` pauses the owned fixture process before moving
one window. The CLI must report the move to 2×, and the private compositor's
`WAYLAND_DEBUG=server` trace must show a new `xdg_toplevel.configure` for
the target size on the fixture surface identified by its unique title.
A fresh native sample must still show the previous size. The test disables that output and verifies
workspace reassignment before resuming the fixture. It then checks the same
single-window journal, crash recovery and reconnect conditions. This tests
an outstanding client resize without assuming a particular protocol serial.

**Regression evidence (#28):** On GNOME 48.7 with `ab2078c`, making 2×
primary moved the panel but left both GTK windows at `x=8`. The bridge now
reports the subsequent work-area change. On the same virtual displays the
control and moved window changed from `(8,40,1264,752)` and `(1288,8,1264,784)`
to `(8,8,1264,784)` and `(1288,40,1264,752)`, then back. The recovered
window was at `(8,32,1264,768)` on the surviving output; the control stayed
at `(8,40,1264,752)`. These are logical coordinates from the independent
Shell observer. Both the occupied and pending scenarios passed locally with
GTK 3.24.49 and Qt 6.8.2. Logical disable is not physical connector removal.

### Local matrix (Linux x86-64, production binaries built from `2c2512c`)

Debian 13 packages unpacked in an isolated worktree, software rendering,
private D-Bus and fresh compositor per run. These are local runs of the
commands above, not hosted workflow results.

| Compositor | GTK 3.24.49 | Qt 6.8.2 | Additional evidence |
| --- | --- | --- | --- |
| GNOME Shell / Mutter 48.7 | Pass | Pass | Both reloaded the bridge; GTK also passed the mixed-output scenario. Observed controls `(8,40,628,752)` and `(644,40,628,752)` on the 1× primary. |
| KWin 6.3.6 | Pass | Pass | GTK startup enumeration also passed. Both original UUIDs and the seeded `skipPager` flag survived restoration. |
| GNOME Shell 46 | Hosted job configured | Hosted job configured | Ubuntu 24.04 was not run locally. |

The mixed-output run observed logical positions `(0,0)` and `(1280,0)`
at 1× and 2× respectively. Other compositor releases,
physical hotplug, screen lock, suspend and browser/IDE interactions remain
separate validation tasks ([#28](https://github.com/accolver/aerogrid/issues/28),
[#29](https://github.com/accolver/aerogrid/issues/29),
[#30](https://github.com/accolver/aerogrid/issues/30),
[#31](https://github.com/accolver/aerogrid/issues/31)).
