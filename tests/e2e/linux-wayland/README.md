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
   AEROGRID_TOOLKIT=qt bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MIXED=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   ```
   Requires GNOME Shell, Mesa software rendering, D-Bus, Python GI and GTK 3.
   The Qt run requires `python3-pyqt6` and `qt6-wayland` on either compositor.
   The runner starts its own headless Shell, user data directories and session
   bus. It installs the production bridge using the daemon installer. A second,
   test-only extension reports Mutter frames, focus and minimized state.
   Each invocation creates two native top levels in one fixture process.
   Missing prerequisites or a bridge that fails to load fail the test.

4. **Live KWin Plasma 6** (Debian 13, virtual framebuffer):
   ```bash
   cargo build --locked --bin aerospaced --bin aerospace
   bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_TOOLKIT=qt bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_EXISTING=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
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
Shell process. The pair stays on the primary while the second output is
enabled and disabled. Recovery runs with that output disabled, followed by
re-enabling it after daemon death. Disabling a logical output does not test
physical connector removal, daemon layout on the 2× panel or migration of
windows from a removed panel.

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
at 1× and 2× respectively. Other compositor releases, primary reassignment,
physical hotplug, screen lock, suspend and browser/IDE interactions remain
separate validation tasks ([#28](https://github.com/accolver/aerogrid/issues/28),
[#29](https://github.com/accolver/aerogrid/issues/29),
[#30](https://github.com/accolver/aerogrid/issues/30),
[#31](https://github.com/accolver/aerogrid/issues/31)).
