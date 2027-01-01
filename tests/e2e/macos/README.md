# L5 Real-OS macOS E2E Verification Harness

This test verifies adoption, tiling, parking and watchdog recovery with real
AppKit windows. The hosted `Desktop validation` job runs the signed fixture
and checks the Rust backend's WindowServer layer snapshot before and after
one window is withdrawn, keeping the other as a control. The full watchdog
scenario needs an Accessibility-authorized Aqua session.

## Prerequisites

1. **Dedicated disposable macOS 13+ Aqua login**, preferably a Tart VM, with
   one display (three for `--multi`), no other window manager, and no unrelated application windows.
   Start the test over SSH as the logged-in GUI user to keep Terminal out of
   the layout. The daemon manages all eligible windows even with isolated IPC.
   Install Python 3, Rust and Xcode Command Line Tools.
2. **Accessibility Permission (TCC):**
   - Stage the bundle once (`cargo xtask bundle-macos`), then grant Accessibility trust to `AeroGrid.app` in **System Settings → Privacy & Security → Accessibility**.
3. Leave that bundle in place until the test finishes. Re-signing it can
   invalidate the Accessibility grant. Set `AEROGRID_E2E_APP_DIR` to the
   containing directory if using an already signed build.

## Running

```bash
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh
```

For the refused-restore regression, use the same isolated login and signed
candidate, then run `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --refused-restore`.
One Cocoa window rejects origin changes after parking. The other must return
to its exact frame and leave the journal. The watchdog and a manual recovery
must leave the refused entry intact. A second manual recovery after removing
the obstruction must restore that window and clear the journal. The test
requires observed refusal counters; an injector that never fires fails.
Capture stdout in a private log outside the work directory. Lines starting with
`RECOVERY ` contain JSON with the fixture IDs, frames, counters and selected journal
fields. Compare the increments across daemon, watchdog and manual attempts.
Require a zero exit and the final cleanup pass before counting a successful trial.

The test launches the signed bundle through macOS LaunchServices. Running
the inner executable directly from SSH can fail Accessibility checks even
after the user authorizes the app. The launcher tracks the exact invocation,
checks the server PID on the private socket before the crash, and reads the
actual exit status from Darwin kqueue. On failure, inspect `daemon.log`
and `test.log` in the retained directory. Keep the test account in the
foreground throughout the run.

## What It Verifies

1. Verify the existing daemon bundle and helpers, then build a separate
   `AeroGridFixture.app` in a private directory under `~/.local/state`.
2. Compare both AppKit window numbers with CLI results for the fixture PID.
   Verify the actual frames against the screen work area and configured gaps.
3. Subscribe to workspace changes, switch to workspace 2 and require both
   windows to reach their own journaled corner positions before `SIGKILL`.
   The fixture measures the actual title bar from its frame and content area.
   The journal must put the window one point inside the horizontal edge and
   exactly one title-bar height above the bottom. The live frame must match
   within the existing one-point tolerance. This catches a stale journal even
   when the window is mostly offscreen.
4. Observe the same windows returning to their saved frames and the watchdog
   clearing the journal. On failure the printed directory retains the reports,
   log and any surviving WAL for diagnosis.

## v0.2.0 prerelease

Build the two targets with the cargo build commands below. For the approved
ad-hoc release, use a fresh output folder and omit notarization and cask generation.

```bash
cargo xtask bundle-macos --release --universal target/aarch64-apple-darwin/release target/x86_64-apple-darwin/release --dmg --out-dir target/preview
hdiutil verify target/preview/AeroGrid-0.2.0-universal.dmg
```

Verify both architectures and signatures inside the mounted image. Follow
the [release checklist](../../../.spec-to-ship/features/v0.2.0/release.md)
and test a browser download on a clean account with Gatekeeper enabled.

## Release Packaging (Universal + Notarization + DMG + Homebrew Cask)

On a macOS release host with Developer ID certificate and `xcrun notarytool store-credentials` keychain profile configured:

```bash
cargo build --locked --release --target aarch64-apple-darwin --bin aerogrid-daemon --bin aerogrid-watchdog --bin aerogrid --bin aerogrid-settings
cargo build --locked --release --target x86_64-apple-darwin  --bin aerogrid-daemon --bin aerogrid-watchdog --bin aerogrid --bin aerogrid-settings

cargo xtask bundle-macos \
  --release \
  --universal target/aarch64-apple-darwin/release target/x86_64-apple-darwin/release \
  --identity "Developer ID Application: <Org> (<TeamID>)" \
  --notarize "<keychain-profile>" \
  --dmg \
  --cask-out target/release/aerogrid.rb
```

## Everyday workspace and layout checks

Use the same disposable foreground session and existing authorized app as above.
Close all application windows, including minimized windows and windows on other
Spaces. The preflight checks the active screen only. From the repo root over SSH
as the logged-in test user, run

```bash
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --daily
```

Each group starts a fresh daemon with a private config, socket and journal.
The fixture reports native IDs, key window and frames. Checks cover horizontal
and vertical tiles and accordions, directional focus, swap and move, resize and
balance, WM fullscreen, floating, a 2×2 grid, flattening, process exit, modes,
config reload, empty workspaces, back-and-forth, window transfers, native
minimize and restore, close, graceful shutdown and exact corner parking.
The grid group reloads different horizontal and vertical gaps, applies asymmetric
outer margins, removes inner gaps, clears all six values, then restores the
original 8-point spacing. It measures every shared edge exactly on the same four
native windows. The platform's one-point bottom inset is separate from the gaps.

The mixed layout cases put a vertical accordion next to a tiled column and
a horizontal accordion inside the top-left cell of a six-window grid. Both
verify focus and the other tiles before returning the child to tiles. Binding commands exercise dispatch
only. Physical shortcuts and macOS Spaces require separate checks.

A group failure is recorded before the next isolated group. A session change,
unexpected process exit or failed cleanup stops the run. The log and private
artifacts are retained on failure. The default crash scenario remains separate.

## Stalled workspace return

Run `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --stalled-unhide`
in the same isolated environment. The harness verifies that truncated and
checksum-invalid copies fail verification without modifying the live journal.
It then stops one of two fixture processes, returns to workspace 1 and waits
for the responsive pair to return and leave the journal. It kills the daemon,
checks the stopped pair still has recovery records, resumes that fixture and
requires all four original frames and journal cleanup. This measures the final
state. A queued AX write may complete on resume, and frame samples cannot rule
out transient movement between observations.

## Rapid workspace switching

On the same empty disposable desktop, run
`AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --stress`.
Leave the keyboard and mouse idle. The test keeps the same daemon and two
fixture windows for 20 batches. Each batch sends 25 workspace round trips
without waiting for intermediate frames, then checks exact native frames,
focus agreement, ordered subscription events and zero outstanding recovery
entries. A separate round trip waits for both journaled corners before
returning. Each batch also exercises service mode, a gap change, invalid
reload and rollback. Shutdown must remove the journal and leave no test processes.

## Native fullscreen and process lifecycle

Use `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --lifecycle`
on the isolated desktop. This changes native Spaces. The fixture records
AppKit fullscreen callbacks, move notifications and resize notifications.
The test focuses A then B in a four-tile row. After B enters and exits native
fullscreen, it must follow A again with exact original frames, matching
workspace membership and native and CLI focus. The second scenario launches
and terminates twelve fixture processes while changing layouts and checks
that only the two original windows remain after each cycle.

The refused-restore trial also requires the control to report moves during
parking and unhide, then no further move or resize notifications through
watchdog recovery, failed replay and final retry. These counters measure
AppKit notifications, not attempted AX calls.

## Partial recovery and visible controls

Run `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --partial-replay`
in the isolated session. Four windows park across two clients. After a graceful
shutdown restores them, the fixture moves a control 40 points. The test then
replays a private copy of the genuine journal via the signed recovery app.

| Client state | Required outcome |
|---|---|
| Stopped | Two failures, two visible skips, unchanged journal bytes |
| Resumed | Four visible skips, journal removed |
| Terminated | Two stale PID skips, two visible skips, journal removed |

No replay may write a restore frame. The fixture checks exact frames and
unchanged move and resize counters. The test resumes the child in a finally
block. The terminated case tests dead processes. It does not force PID reuse.

Before replay, a separate session makes only its new private journal directory
read-only, verifies file creation fails, and requests another hide. Ten fresh
AppKit observations must show the existing journal and both window frames
unchanged. The harness restores permissions in a finally block and requires a
newer two-entry journal and both parked frames after writes resume.

The lifecycle suite also opens and dismisses an attached sheet, a popover and
a floating utility panel in a separate fixture session. While each is visible
the original tiled frames must stay exact. The panel must appear with its own
native ID, matching process ID and floating layout. After dismissal only the
original two tiles may remain. The check covers AppKit fixture behavior and
does not establish compatibility with every application's custom dialogs.

## Three physical displays

Use the same isolated foreground login and authorized bundle. Arrange three
extended displays in advance and keep them connected throughout the run.
Start with the laptop on the left, then repeat with another screen on the
left, one above and an external primary. Record the actual AppKit coordinates.
Use a mix of Retina and 1× screens to check scaling.
For #51, reject the single-screen fixture first. In the same login, require
the subsequent multi-screen run to start without a restoration prompt.

```bash
stage=$(mktemp -d)
bash tests/e2e/macos/build_fixture.sh "$stage/single"
bash tests/e2e/macos/build_fixture.sh "$stage/multi" --multi
python3 -B tests/e2e/macos/check_rejection.py "$stage" multi
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --multi
```

The separate Swift fixture checks for three screens and an empty desktop.
Three processes each open two windows. The harness compares CLI monitor
numbers and main status with AppKit, moves a nested grid between all screens,
then checks tiled pairs, native focus and independent workspace switches.
It compares the exact journal, title bar, window size and visible width across
all three full display frames. A clear upper edge is valid only when the
source's lower corners are obstructed. Two independent SIGKILL trials leave
four and six windows parked, respectively. Require exact restoration, unchanged
visible controls, no journal and clean shutdown. A screen-index mismatch fails
the overall run even if individual geometry groups pass.

Preserve stdout privately for the AppKit snapshots and `PARKED` records.
The harness retains the work directory on failure. This fixed-layout suite
does not change system settings or exercise cable disconnection.

### Operator-assisted unplug and crash recovery

Run both the ordinary transfer and a second transfer with
`AEROGRID_SETTLED_UNPLUG=1` in the same disposable setup. The second
waits for the exact single-tile AppKit frame on the middle screen before
hiding. A tall portrait display between shorter displays exposes a
[reconnect regression](https://github.com/accolver/aerogrid/issues/8)
that the ordinary fast transfer can miss. Keep the same recovery and
visibility assertions for both timings. The two primary-display controls
must retain their exact pre-crash frames throughout the reconnect check.
The one-second interval starts once the same primary returns with unchanged
geometry, work area, scale and rotation. Display index changes are allowed.

For the experimental oversized-tile recovery trial, add
`AEROGRID_EXPERIMENTAL_MINIMIZE=1` to the disposable `--multi-unplug`
invocation below. Use a middle display whose full tile cannot fit either surviving
work area. Test both a tall portrait and a wide landscape display. The
harness waits for the full tile, AppKit's native
minimized flag and a confirmed `MacMinimized` record with no corner.
Leave the Dock and test windows untouched. The helper must exit before
reconnect, with the entire fixture visible and the journal cleared.
An unconfirmed `MacMinimizePending` record cannot authorize restoration.
Keep the failure directory if that happens. Do not enable this experiment
in a personal session. A second user minimization can be indistinguishable
from one owned by the manager.

Repeat with `AEROGRID_RAPID_TRANSFER=1` as well. This sends the sibling
transfer immediately after the workspace change. Both timings require
the same full-height control frame, native minimized flag and confirmed
journal record before the disconnect prompt.

With the main display on the left and a detachable display in the middle,
run `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --multi-unplug`.
Use the disposable desktop only. Disconnect the center display when the
fixture prompts, wait for the reconnect prompt, then reconnect that display.
Each physical action has a three-minute deadline. Keep both other displays
connected. Do not switch users or interact with other windows.

The test starts with one visible and one parked window on the removable
screen. After removal, macOS may relocate either window. The test requires
a journaled, physically inaccessible window from that pair before killing
the daemon. It verifies recovery and exit while the display is absent,
then requires all four original windows to stay reachable after reconnect.
A setup timeout is inconclusive for crash recovery. Preserve the failure
directory and compare BEFORE, RESTORED and the final frames.


### Operator re-minimization during crash recovery

Use the same disposable three-screen setup, authorized bundle and multi
fixture as the cable test. Keep all cables attached. Choose the monitor
number of the oversized tile. Run `manager`, `live` and `suspended` on
the same monitor, using a fresh private work directory for each run.

```sh
WORK=$(mktemp -d "$HOME/ag-remin.XXXXXX")
AEROGRID_DISPOSABLE_AQUA=1 AEROGRID_EXPERIMENTAL_MINIMIZE=1 \
  python3 -Bu tests/e2e/macos/reminimize.py "$WORK" \
  "$APP/Contents/MacOS" "$FIXTURE" 2 manager
```

Set `APP` to the signed app bundle and `FIXTURE` to the multi fixture
executable. In the `manager` control, leave the minimized tile untouched.
The test suspends the daemon and requires recovery to restore the tile
to its exact original frame, preserve the visible sibling and clear the
journal. This catches a recovery path that simply skips all minimized
windows. For `live` and `suspended`, follow the other window's prompts.
Restore the minimized window from the Dock and wait for the yellow-button
prompt before
minimizing it again. The suspended variant stops only the private daemon
after confirming the journal entry. Both runs require the same window
to stay minimized after SIGKILL, the visible control to stay unchanged
and recovery to exit with no journal. The suspended case currently
fails [#58](https://github.com/accolver/aerogrid/issues/58).

### Resize before parking on the built-in display

Use a disposable foreground Aqua login with three extended screens, the
built-in display on the left and a clear left edge. Stage and authorize
the signed app once. Keep the native minimization experiment disabled.
Choose the spatial number of an external monitor where the full tile
exceeds at least one dimension of each alternative work area.

```sh
export AEROGRID_DISPOSABLE_AQUA=1 AEROGRID_EXPERIMENTAL_RESIZE_PARK=1
export AEROGRID_UNPLUG_MONITOR=2
AEROGRID_RETURN_ONLY=1 bash tests/e2e/macos/run_e2e.sh --multi-unplug
AEROGRID_CONNECTED_CRASH=1 bash tests/e2e/macos/run_e2e.sh --multi-unplug
bash tests/e2e/macos/run_e2e.sh --multi-unplug
AEROGRID_RAPID_TRANSFER=1 bash tests/e2e/macos/run_e2e.sh --multi-unplug
```

Repeat with monitor 3 if eligible. Leave all screens attached until the
fixture requests a disconnect. The first command verifies three workspace
returns. The second kills the daemon with screens attached and requires
the full original frame. The last two kill it during a physical unplug,
then wait for all recovery processes to exit before reconnecting.
Inspect the recorded temporary size, original restore rectangle and exact
one-column anchor. A tile already brought onscreen by AppKit during
unplug becomes a visible control for recovery. Both physical trials fail
after reconnect if the reduced tile was exposed before SIGKILL, even when
the watchdog successfully restored the sibling. Require every window to
remain reachable after reconnect. Overlap is possible when recovering to
a smaller work area.

For a separate [#59](https://github.com/accolver/aerogrid/issues/59)
operator control, repeat each orientation with the same exports and
`AEROGRID_OPERATOR_MOVE=1 bash tests/e2e/macos/run_e2e.sh --multi-unplug`.
This requires an already exposed reduced tile and a stranded sibling.
When prompted, drag the reduced tile by its title bar to a different
visible position on the built-in screen and release within 150 seconds.
Avoid the screen edges. The test suspends only the private daemon,
requires a native move event and an unchanged journal, then kills the
daemon and checks the exact user-selected frame through recovery and
reconnect. A pass covers recovery of operator-moved windows only.
It does not prove that the live daemon kept a workspace hidden.

Keep the same build available until all trial journals are cleared. An
older reader cannot authenticate a journal containing `parked_size`.

### Menu bar popover (#345)

For the standalone control test, use a foreground macOS login. It creates its own
status item and synthetic workspace list. It does not start a window manager,
write preferences or capture any other application's window. The screenshot
path is optional. Keep the popover in focus while the fixture runs.

```sh
captures=$(mktemp -d)
AEROGRID_POPOVER_CAPTURES="$captures" cargo run --locked -p aero-backend-macos \
  --features popover-smoke --example popover-smoke
```

Inspect the light and dark images for clipped labels, active check, icon selection,
badge placement, button contrast and the position of the inline editor. This
fixture does not authorize a write. For the complete signed-bundle walkthrough,
use the disposable Aqua setup above with a private, explicit test configuration:

1. Open Finder windows on two workspaces. Verify grouping, overflow and keyboard
   access, including on a short screen. The workspace name switches workspaces;
   clicking an app icon changes neither the active workspace nor the file.
2. With Settings closed, toggle floating and choose a different destination.
   Verify the accepted config, unchanged existing windows, placement of a new
   Finder window and persistence after reopening. Clear the preference and
   compare unrelated TOML and comments. Repeat while paused without enabling.
3. Verify **Manage app rules** highlights Finder. Keep a dirty draft open. Confirm
   the inline editor cannot override it. Repeat with a source change and a stale
   icon after the last window closes. Check a failed save separately from a
   successful save whose reload is unconfirmed.
4. Check Tab, Shift-Tab, Space, Return, nested Escape, VoiceOver names, outside
   dismissal, Secure Input warnings, mode exit and recovery access. Verify no
   focus-follows-mouse switch while open. Lock and unlock with the editor open;
   confirm stale actions cannot execute and pointer focus resumes afterward.

### Physical title-bar dragging

Use the foreground disposable three-display setup with the laptop on the left.
Build the multi-display fixture, stage and authorize the signed app, and close
unrelated windows. From the repo root use a new short work path.

```sh
work=$(mktemp -d)
AEROGRID_DISPOSABLE_AQUA=1 python3 -Bu tests/e2e/macos/titlebar.py "$work" \
  "$stage/AeroGrid.app/Contents/MacOS" \
  "$stage/AeroGridFixture.app/Contents/MacOS/AeroGridFixture"
```

Drag by the native title bar. Swap the right tile onto the left. Hold Option
before grabbing the same window, drag it down and release Option before
mouse-up. Move the floating window to the right, then press Option-Shift-;
and release all modifiers before F. Drag the indicated tile to the middle
display. Check the menu bar for three visible workspace names, vertical
separators and bold focus. Record visual confirmation and physical key
delivery separately from frame assertions. An IPC trigger cannot prove
that the keyboard shortcut reached the app.
