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

3. **Live GNOME Shell** (Ubuntu 24.04 in `.github/workflows/desktop.yml`):
   ```bash
   cargo build --locked --bin aerospaced --bin aerospace
   bash tests/e2e/linux-wayland/run-compositor.sh gnome
   ```
   Requires GNOME Shell, Mesa software rendering, D-Bus, Python GI and GTK 3.
   The runner starts its own headless Shell, user data directories and session
   bus. It installs the production bridge using the daemon installer. A second,
   test-only extension reports actual Mutter frames and minimized state for
   two native GTK clients. The test checks CLI adoption, tiling, workspace
   events, journal entries and automatic restoration after daemon `SIGKILL`.
   Missing prerequisites or a bridge that fails to load fail the test.

4. **Live KWin Plasma 6** (Debian 13, virtual framebuffer):
   ```bash
   cargo build --locked --bin aerospaced --bin aerospace
   bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_EXISTING=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
   ```
   Use `Containerfile.kwin` and the read-only mounts in
   [desktop.yml](../../../.github/workflows/desktop.yml) on hosts without Plasma 6.
   An independent QML observer records KWin UUIDs, geometry, minimized state
   and taskbar/switcher/pager flags. The test matches the daemon's integer
   handles by fixture PID and distinct caption, then checks that the same
   UUIDs regain their original frames and flags after daemon death. The second
   scenario maps both windows before enabling the bridge via KWin reconfigure,
   exercising startup enumeration separately from `windowAdded`.

   Both runs replace the installed script while workspace 1 is hidden.
   The private compositor must report the script unloaded, restore both
   original frames and skip flags, then load the script and automatically
   hide the same UUIDs under a newer journal sequence on the same daemon.
   A round trip to workspace 1 checks native focus, journal pruning and
   a fresh hide before the separate SIGKILL recovery check.

5. **Protocol suite in a container (`Containerfile`)**:
   ```bash
   podman build -t aerogrid-wayland-e2e -f tests/e2e/linux-wayland/Containerfile .
   podman run --rm aerogrid-wayland-e2e
   ```
