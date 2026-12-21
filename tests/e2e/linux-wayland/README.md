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
   # Private Clutter keyboard: Alt+S, bridge reload, bare H, Escape, Alt+S, Escape.
   AEROGRID_MODAL=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_GESTURES=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MINIMIZE_REFRESH=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_TOOLKIT=qt bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_GNOME_WAL_COLLISION=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_GNOME_WAL_COLLISION=1 AEROGRID_GNOME_WAL_DELAY=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_GNOME_RESTORE_FAILURE=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_GNOME_TRAY_QUIT=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MIXED=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MIXED=occupied bash tests/e2e/linux-wayland/run-compositor.sh gnome
   AEROGRID_MIXED=pending bash tests/e2e/linux-wayland/run-compositor.sh gnome
   bash tests/e2e/linux-wayland/test-gnome-teardown.sh
   ```
   Requires GNOME Shell, Mesa software rendering, D-Bus, Python GI and GTK 3.
   The Qt run requires `python3-pyqt6` and `qt6-wayland` on either compositor.
   The runner starts its own headless Shell, user data directories and session
   bus. It installs the production bridge using the daemon installer. A second,
   test-only extension reports Mutter frames, focus and minimized state.
   The lifecycle runs create two native top levels in one fixture process.
   Missing prerequisites or a bridge that fails to load fail the test.
   A passing fixture also requires Shell to exit normally on SIGTERM. The
   Debian teardown control withholds SIGTERM to verify that forced cleanup
   fails a passing run and preserves an earlier readiness failure.

   `AEROGRID_GNOME_RESTORE_FAILURE=1` makes the disposable extension throw
   before unminimizing one live fixture. Check the partial shutdown reply,
   unchanged journal across shutdown and a failed D-Bus recovery, then
   a successful one-window `--recover-only` retry and journal removal (#166).

   `AEROGRID_GNOME_TRAY_QUIT=1` activates the Shell panel’s **Quit AeroGrid**
   menu item instead of sending SIGKILL. Both hidden tiles must return before
   disconnect recovery, with a clean daemon exit, no WAL and both sockets gone.

   The GNOME 46 and 48 desktop jobs run `AEROGRID_MODAL=1` in a separate
   headless session with its own observer and no client windows. It checks
   Mutter's Alt+S registration, Shell modal depth and focused actor identity
   against the daemon's mode across extension disable/re-enable. A bare H
   must change modes after replay, and unbound Escape must restore a working
   Alt+S. Only the private headless Shell creates the virtual keyboard.
   Writer saturation is covered separately by the `pressure_correction`
   tests in `aero-daemon`'s `l4_adversarial` suite.

   **Interrupt a show before native dispatch ([#35](https://github.com/accolver/aerogrid/issues/35)):**
   ```bash
   cargo build --release --locked --bin aerospaced --bin aerospace
   AEROGRID_MID_SHOW=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   ```
   Move one GTK window to workspace 2 and keep its sibling visible. On
   `enable off`, the disposable bridge drops the newer `ShowAndMove` for
   the owned hide and subsequent commands, leaving socket reads and EOF
   handling active. Kill only after observing that generation on the same
   stream, a minimized target and its sole `WaylandMinimize` journal entry.
   Require the real disconnect timer to arm and fire, both native frames
   to survive exactly, and zero control position, size or minimize signals
   since the sibling expanded. The one-entry journal must remain byte-identical
   after SIGKILL: compositor recovery does not write daemon storage.

   **Interrupt extension replacement (#35, GTK on GNOME 48.7):**
   ```bash
   AEROGRID_GNOME_REPLACE=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   ```
   Use the same release build. The private Shell disables the extension,
   synchronously restoring its hide, then enables it again. Check the new
   socket's visible Hello and withhold only the real `WindowHidden` reply
   for the newer owned re-hide. Kill the daemon while that reply is pending
   and the matching renewed journal is durable. Require one disconnect
   restoration after at least three seconds, exact frames and Mutter flags,
   zero visible sibling changes and an unchanged journal after death.

   **Interrupt the prune after native show (#35):**
   ```bash
   AEROGRID_GNOME_PRUNE=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome
   ```
   Use the same release build plus `cc` and a dynamically linked daemon.
   Only the disposable daemon loads the rename probe. Arm it after the
   owned hide; let `enable off` run normally. The writer must reach
   `rename` with a newer empty candidate after the bridge observes a
   visible, unowned target sending `FrameApplied`. Verify both native
   frames while the writer is blocked, then SIGKILL. With no remaining
   owners, grabs or modal, Shell should arm no timer. Require fresh Mutter
   observations spanning at least three seconds after disconnect, one
   target unminimize, no control mutations and unchanged inodes and bytes
   for both the published journal and the exact rename source.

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
   a third Hello (#89). The installed test copy also sends a Hello on
   `enable off` with both hides owned. Check both original frames and the
   empty journal before re-enabling, re-hiding and testing crash recovery
   (#108). Then disconnect immediately after inactive config, require replay
   within the three-second recovery timer (#118), and on the next disable
   send a pre-hide visible Hello followed by both delayed Hidden replies
   (#117). Check native frames and disk WAL without CLI probes between
   disable and convergence. L4 holds Stage A to force cancellation ordering.
   **Manual Debian 13 repeat (#260):** On a ref containing this diagnostic, run
   `gh workflow run desktop.yml --ref BRANCH -f diagnostic=gnome48-refresh`.
   This Linux-only job builds once and runs ten fresh GNOME 48 GTK containers.
   It stops on the first failed or incomplete sequence through SIGKILL recovery.
   Check `attempt-NN/failure.json` in the three-day failure artifact for the
   passed checkpoints, filtered pre-query evidence, WAL timings and the
   focused workspace reported by the subsequent CLI query, when available.
   For #260 the last pass is `new workspace 2 event` **after** reload and prune.
   Default dispatch, push and PR runs use the normal desktop suite.

   For the second hide after the same-stream refresh (#230), retain the
   returned visible frame sequence and the current same-daemon WAL sequence
   before switching away. Both must advance. Do not wait for an empty journal
   here: that would serialize the hide behind the preceding prune.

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

   For GNOME re-hide failures (#92), `failure.json` freezes `bridge` before the
   queries. The private runner appends a test-only shim to the installed copy.
   Its last 96 events use increasing `order`, monotonic microseconds `us`, and
   a `stream` number per socket (zero means disconnected). A same-stream Hello
   is not a reconnect. Check `dropped` (overwritten events), `errors`, and
   `observerSeq`/`flushedUs` for gaps or staleness. `rehide-live.json` can
   advance during cleanup. The ring retains separate reconnect, close, disable
   and WAL warning summaries. Only the warning class and sequence are included.

   For Qt initial adoption (#274), `failure.json` also freezes `native.area`
   and `adoption` before diagnostic queries. The separate 64-event history
   records `created` (initial frame), `destroyed`, `target` (batch receipt),
   `readback` (immediate `FrameApplied`
   attempt), `geometry` (actual `WindowGeometryObserved` attempt), and focus
   events. Rectangles are `[x,y,width,height]`. Match by stream, native ID and
   `tx` (targets and readbacks only). `focus` and `focus-attempt` use a
   separate focus generation. Desktop focus omits `id`. Compare monotonic `us` across histories;
   `order` is local to each ring. This does not establish daemon receipt.
   Check `sameSample` (observer sequence), `bridgeAligned` (re-hide order),
   `dropped`, `errors` and `flushErrors` before interpreting a missing event.
   The Qt heartbeat updates every sample even when the bridge is quiet.
   `AEROGRID_GNOME_TRACE=keep` also retains `adoption-live.json` on success
   in the specified diagnostics directory; cleanup can advance this file.

   Compare `hide` and `show` receipts by `id`, `tx` and `unhide`; compare their
   immediate `-result` states with Mutter `notify`, `pending`, `owned` and
   independent native frames. `focus` uses its own generation. An `-attempt`
   records a call to send, not delivery; `depth` and `refresh` are pre-send
   samples. `locked` is Shell session state, not the daemon's lock fence.
   Missing receipts cannot distinguish a daemon omission from lost delivery
   or trace gaps. Use `AEROGRID_GNOME_TRACE=0` for an uninstrumented control,
   or `AEROGRID_GNOME_TRACE=keep` with an existing `AEROGRID_DIAGNOSTICS`
   directory to retain the live trace on success.

   To compare temporary-file creation in the observer directory (`0`) and
   `$XDG_STATE_HOME/aerospace-rs` (`1`) on the same filesystem, use one
   debug build for both private Qt sessions:

   ```bash
   for state in 0 1; do
       AEROGRID_TOOLKIT=qt AEROGRID_GNOME_OPEN_SCHED=1 AEROGRID_GNOME_STATE_WAL=$state \
           bash tests/e2e/linux-wayland/run-compositor.sh gnome || exit 1
   done
   ```

   These are diagnostic runs only. Compare the worker counters with the open
   interval; elapsed time alone does not establish directory contention.
   Both failure snapshots read the selected journal. Collision injection,
   release benchmarks and soak runs are separate.

   The private trace also sets `AEROGRID_GNOME_WAL_TIMINGS=1` on the GNOME
   daemon outside budget runs. After freezing native, journal and bridge
   evidence, the first query (bare `debug-windows`) reads a local snapshot
   without asking Shell for client details. `failure.json` stores only
   validated `wal_timings` lines (up to six) and `hide_decisions` (up to
   eight GNOME hide packets at coordinator entry, #249). Each can report
   `busy` independently; `[]` means empty or unavailable. Match
   `seq` to each warning, including both the original attempt and retry.
   `submitted_us` is the start relative to the oldest retained submission
   in this snapshot. Other offsets are microseconds from each submission.
   For example, subtract `submitted_us + verdict` of the first deadline
   from the next `submitted_us` to measure the gap before the retry. Add
   the second verdict offset for the spacing between deadlines. Compare
   that spacing with the interval between matching Shell warning receipts
   to detect bunched delivery. Do not subtract Shell timestamps from daemon
   offsets or compare origins across snapshots; eviction rebases the clock.
   Compare `queue` (worker entry), `locked`, `rename`/`renamed` and `returned`
   with `wait` and `verdict`. A return before the deadline verdict can indicate
   delayed acknowledgement; a later rename does not authorize a hide.
   `hide_dispatch` means admitted, not delivered. See TDD §6.2.

   On an unchanged soak journal compare proposed `seq` with `previous_wal`.
   Match `plan` and `seq` across rings. `pending` has no recorded decision;
   `submitted` enters WAL submission, not necessarily worker execution.
   `no_hello`, `shutdown`, `superseded`, `minimize_failed`, `stage_a_rejected`
   and `stage_a_superseded` stopped before submission. An absent newer
   decision cannot distinguish Brain suppression from delayed or dropped
   packets, ring eviction or unavailable diagnostics. Do not probe during churn.

   The separate Ubuntu GTK collision step arms a private daemon-only rename
   shim before re-enabling the bridge. At the reconnect prune, while the
   writer is serialized, it reserves the next temporary suffix exactly once.
   This counter advances on exclusive create attempts, independently of WAL
   sequence numbers. With `AEROGRID_GNOME_WAL_DELAY=1` the shim injects 80 ms
   latency on the first rename. Require a rendered WAL 2 timeout, successful
   late publication without hide dispatch, and WAL 3 native retry. The prune
   uses temp 3, so temp 4 must block WAL 5 and WAL 6 must authorize re-hide.
   The observer pairs `wal-warning.json` with
   `frames.json` by sample sequence. A fresh sample must show the file-exists
   warning for the failed write and both clients hidden under the retry WAL
   before any CLI probe. The trace then checks the failed and admitted sequences
   in the timing snapshot. This demonstrates a failure mechanism, not the hosted cause
   (#92). A late write after timeout can also publish entries without a hide.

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
   AEROGRID_KWIN_PRIORITY=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_SHORTCUT=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_OCCUPIED=equal bash tests/e2e/linux-wayland/run-compositor.sh kde
   AEROGRID_KWIN_OCCUPIED=1 bash tests/e2e/linux-wayland/run-compositor.sh kde
   ```
   The optional [KWin small-resize reproducer](kwin-delta.md) adds a static
   panel and client/bridge tracing. Its extra dependencies are only needed
   for that probe.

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

   The opt-in GTK shortcut check (#30, #269) verifies Ctrl+Alt+Shift+9 through
   KGlobalAccel `shortcutKeys` and calls `invokeShortcut` on the private
   virtual KWin's verified bus connection before and after script replacement.
   Each invocation must switch to workspace 2 with a fresh subscriber event,
   exact native frames, focus and visibility checks, and both WAL entries.
   It then kills the daemon and requires the old action to lose its keys
   before restart. The replacement daemon must register a distinct action
   and switch workspaces on invocation. This tests service dispatch, not
   physical key recognition or #32 latency.

   The KDE job also runs the priority regression (#237) with KWin 6.3.6, `kscreen-doctor`
   (`libkscreen-bin` on Debian), Qt 6 Wayland and the GTK fixture dependencies.
   It passes the verified private KWin socket to KScreen, starts the daemon
   with the 2× output first in priority, then switches to 1× and back without
   moving either output. Two fresh observations per state must agree on
   priority, stable IDs, focus and exact GTK frames.

   **Per-monitor gaps (#263), private KWin 6.3.6 evidence.** In a scratch copy
   of the `equal` case, replace `outer.right = 8` in `desktop.py` with
   `outer.right = [{ monitor.main = 8 }, 625]`. In `kwin_occupied.py` after
   the first `move(2)`, keep both GTK windows on their outputs. Sample the
   observer's frames by original UUID, then use the verified private socket
   via `doctor(work, "output.Virtual-1.priority.1", "output.Virtual-0.priority.2")`
   and sample again. Require fresh increasing observer sequences, unchanged
   1280×800 1× output geometry, both windows unminimized and agreement
   between QML order and `list-monitors --format '%{monitor-name}|%{monitor-is-main}'`.
   Stop before the ordinary equal-width assertions. With `1442cc0` both
   widths stayed 1264 in both states. With `7c16733` the observed frames
   were `(8,8,1264,784)` and `(1288,8,647,784)` before reversal, then
   `(8,8,647,784)` and `(1288,8,1264,784)` after. All 30 samples per state
   agreed in each run. This checks native frames independently of the
   `per_monitor_gaps_follow_primary_changes_without_moving_outputs` dispatch test.

   The Debian KDE job runs both occupied-output cases (#242, #28) after
   priority, each in a fresh private KWin 6.3.6 session with its own D-Bus
   and verified Wayland socket. The 20-minute job budget includes both
   builds and six individually bounded sessions. `equal` moves the unfocused
   GTK tile to a 1× secondary and back. `1` repeats the round trip at 2×,
   reoccupies that output, then disables it. Only the displaced tile may
   be minimized and journaled.
   With the daemon killed and the output still disabled, both windows must
   be reachable with their original flags. Re-enabling the output must
   preserve reachability and the stationary control's exact frame.

   The single-output GTK and Qt lifecycle runs replace the installed script while workspace 1 is hidden.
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

   KWin soak and loaded failures use the same title-free `failure.json`.
   Compare `previous_seq` and `previous_wal` with the failure-time samples
   for the pending `workspace`. Soak includes the latest daemon and compositor
   resource counters. Both loaded variants scope the report to the GTK client
   group (50 windows across 15 processes). If pre-mapping fails before daemon
   launch, only native and journal samples are attempted.

   For [#212](https://github.com/accolver/aerogrid/issues/212), compare each
   `reload_1_` / `reload_2_` parked, fence, shown and rehidden sequence with
   `last_pair_seq` (last two-client probe) and `native.seq` (last complete
   report, even without both clients). The fence can predate unload. If no
   newer sample exists, restoration is unknown. During the two reload cycles
   `scripts_after_failure` records KWin's script registrations after saving
   the initial evidence, before CLI queries. A loaded observer does not prove
   its timer fired. `unavailable` means the private owner or reply could not
   be verified. Each diagnostic D-Bus request has the same limits as the CLI.

   To exercise this failure path in a disposable runner copy, disable
   `ag-observerEnabled` alongside `aerospace-rsEnabled` in the first
   `toggle(False)` config write. Run the private Qt command above. Require
   the unload timeout, both scripts reported `false` and no newer tick.
   As a separate control, leave the observer enabled but stop its QML
   timer on the first report with both clients minimized. Require the
   same timeout with `ag-observer: true` and `aerospace-rs: false`.
   Neither injected failure counts as a lifecycle pass.

5. **Protocol suite in a container (`Containerfile`)**:
   ```bash
   podman build -t aerogrid-wayland-e2e -f tests/e2e/linux-wayland/Containerfile .
   podman run --rm aerogrid-wayland-e2e
   ```

## Native lifecycle evidence

For #191, run `AEROGRID_BLOCKED_RELOAD=1 bash tests/e2e/linux-wayland/run-compositor.sh gnome`
and repeat with `kde`. The private fixture holds a reload FIFO open across
SIGTERM, checks native restoration and bounded clean exit, then starts a
successor on the same socket and journal for a normal hide and shutdown.

For direct `s.lock` evidence run `bash tests/e2e/linux-wayland/run-runtime-lock.sh gnome`
and repeat with `kde`. A test-only pending task opens the same lock independently
when Tokio cancels it. The harness requires contention there and immediately
after `shutdown_timeout`, then successful acquisition after session release.
The FIFO writer remains open through daemon exit. The successor uses the
regular binary.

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
