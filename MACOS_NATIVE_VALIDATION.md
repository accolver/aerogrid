# macOS native validation · 2026-12-22

Track remaining work in the [macOS daily-driver checklist](MACOS_TODO.md).

## Disposable login on ae54f55 · December 22

The installed arm64 build on macOS 27.2.1 used one built-in display
(1800 × 1169). This evidence predates v0.2.0 packaging.

- [Everyday and recovery checks](https://github.com/accolver/aerogrid/issues/26#issuecomment-7937164659) passed 14/14 twice and 10/10 forced exits. Lifecycle, refused restore, partial replay and stalled unhide were exercised.
- [Stress run](https://github.com/accolver/aerogrid/issues/65#issuecomment-7935494235) exercised 1,040 focus events and 20 reloads with clean exits.
- [Sleep and wake](https://github.com/accolver/aerogrid/issues/18#issuecomment-7937269992) passed twice with fixture roles reversed. Frames and journal stayed identical. The unlock notification initially reported key=-1. The first automatic sample after wake and unlock matched focus without injecting a focus command.

Manual Spaces switching and a second monitor remain unverified in this run.

## Compact menu and physical title-bar movement

Tested `ecca3de` on macOS 27.2.1 in a disposable foreground Aqua login with
three mixed-scale displays. The signed executable SHA-256 was
`8dbfda1de27f003de5e966a7a449701dee617cb7d2ea4e5b7dddde5ff95890bc`.
The [physical test](tests/e2e/macos/README.md#physical-title-bar-dragging)
used two standard AppKit windows and an isolated config.

| Check | Outcome | Evidence |
| --- | --- | --- |
| Release-only AX motion | PASS in deterministic tests | The prior implementation left the dragged tile at x=960 instead of swapping to x=0. Both release orders now pass, including Option, cancellation and focus-loss controls. |
| Menu snapshot and formatting | PASS in automated tests | Three spatially ordered workspace names, middle-only workspace change and bold UTF-16 ranges including emoji. |
| Physical swap | PASS | Two swaps exchanged the native IDs at x=8 and x=760 with 744×932 frames. |
| Option held through mouse-up | FAIL for free placement | The window ended at (0,33,756,949), consistent with native half-screen tiling. See [#61](https://github.com/accolver/aerogrid/issues/61). |
| Release Option before mouse-up | PASS | The window stayed floating at (15,313,744,932). Its sibling expanded. A plain drag moved the floating window to (520,228). |
| Physical service shortcut | FAIL | Option-Shift-semicolon then F did not re-tile. Another probe timed out. The command-line fallback triggered both bindings, re-tiled and returned to main. See [#16](https://github.com/accolver/aerogrid/issues/16). |
| Drag after re-tiling | PASS | The dragged tile filled (1520,38,1904,1033) on the middle screen. The sibling filled (8,41,1496,932) on the laptop. Clean exit. |

The first launch preceded Accessibility approval. The authorized build
passed the physical drag checks above. Review identified stale cancelled
moves and focus loss, both covered by regressions. Still open are
[missing release under continuous geometry events](https://github.com/accolver/aerogrid/issues/60)
and [browser-specific behavior](https://github.com/accolver/aerogrid/issues/39).
A stuck window in another app may have a separate cause.

`cargo xtask check`, `cargo xtask security`, `cargo machete` and
`cargo xtask bundle-macos --release` passed. Local security skipped
cargo-audit and zizmor. Shell, config and IPC fuzz smoke passed 25,000
iterations each. During the upgrade the old app reported missing AX
access. The new recovery-only pass preserved two visible windows,
skipped one stale PID and cleared the journal before normal launch
([#10](https://github.com/accolver/aerogrid/issues/10)).

## Resize before parking on the built-in display

Tested `5927caa` on an M4 Pro running macOS 27.2.1 in disposable Aqua.
The built-in display was 1512×982 at 2×. The two external displays were
1920×1080 at 2× and 1440×2560 at 1×. The signed daemon SHA-256 was
`0198f9bdb9e294e7a7adc626348a7e25bf5884beaddbe0e9748faccdbd35bd12`.
The [trial](tests/e2e/macos/README.md#resize-before-parking-on-the-built-in-display)
used `AEROGRID_EXPERIMENTAL_RESIZE_PARK=1` with native minimization off.
The watchdog retains its existing exit behavior.

### What failed during development

The original planner selected the external corner. Regression tests now
check the reduced anchor, preservation of original dimensions, failed
re-anchoring, changed identity, newly covered positions and journal
checksums. A first native attempt restored a 1424×2513 tile at 1424×1081
twice. AppKit still constrained expansion to the old screen immediately
after a move. Moving first and expanding immediately also yielded
1904×944 instead of 1904×1033. Exact verification retained these failed
records. The fix verifies the intermediate frame and allows one 100 ms
settling interval per process inside the existing recovery deadline.
Independent design and implementation reviews led to additional identity
and live display checks before writes. The final review found no remaining
high or critical issues.

### Final signed build

| Test | Result | Native evidence |
| --- | --- | --- |
| Workspace return | PASS 6/6 | Three cycles per orientation. The tile parked at (−1199,950) at 1200×800 and returned to its original frame with ownership cleared. |
| Connected SIGKILL | PASS 10/10 | Five portrait and five landscape trials restored the exact original frame at (3440,−99,1424,2513) or (1520,38,1904,1033). Three visible controls stayed unchanged each time. |
| Physical disconnect, SIGKILL and reconnect | PASS 2/2 for reachability | One per orientation. Recovery restored the stranded sibling, preserved visible controls, cleared the journal and exited before reconnect. All four remained reachable. |
| Keeping the reduced tile hidden through unplug | FAIL 2/2 | AppKit exposed the tile at (0,182,1200,800) before SIGKILL. Recovery preserved it there. It stayed reduced after reconnect. See [#59](https://github.com/accolver/aerogrid/issues/59). |

The preceding build passed six physical reconnect trials including two
rapid sibling transfers. Those runs preceded the final pre-move display
check and are excluded from the table. Keep [#8](https://github.com/accolver/aerogrid/issues/8)
and [#9](https://github.com/accolver/aerogrid/issues/9) open. The trial is
opt-in. A crash between resizing and parking can leave a visible reduced
window. Third-party apps and other screen arrangements remain unverified.

Ran `cargo xtask check`, `cargo xtask security`, `cargo machete`,
`cargo xtask bundle-macos --release --out-dir "$PWD/target/fit/fit8"`,
`bash tests/e2e/macos/build_fixture.sh "$PWD/target/fit" --multi` and
`python3 -B tests/e2e/macos/test_unplug.py` (3/3). All passed, including
the bundle signing and link audits. Local security skipped cargo-audit
and zizmor because they were unavailable. An earlier concurrent build
hit [#56](https://github.com/accolver/aerogrid/issues/56). Three isolated
repeats and the final workspace check passed. Instrumented libFuzzer
smoke runs completed 25,000 iterations each for shell, configuration
and IPC framing. The native runs used the staged bundle via LaunchServices
and `python3 -Bu tests/e2e/macos/unplug.py` with an isolated directory
per trial and the runbook flags. All 14 final trials shut down cleanly.

## Landscape tiles and operator ownership

Tested on the M4 Pro in foreground disposable Aqua on macOS 27.2.1.
The laptop was 1512×982 at 2×, the middle landscape screen 1920×1080
at 2× and the right portrait screen 1440×2560 at 1×. The isolated
configuration used 8-point gaps. All trials used signed bundles launched
through LaunchServices. Recovery kept its existing exit behavior.

| Trial | Result | Native evidence |
| --- | --- | --- |
| Baseline landscape selection on 5fd54ba | FAIL | A 1904×1033 tile fit neither alternative. Height alone allowed corner parking because the portrait display was tall enough. |
| Landscape corner control | FAIL | Recovery exited with four reachable windows and a cleared journal. Reconnection stranded one at (−391,1048,1904,1033). An earlier wrong-cable attempt stopped before SIGKILL and is excluded. |
| Landscape cable removal on 2e449c7 | PASS 3/3 | After the confirmed minimize, the sibling moved to the same monitor. All four windows were reachable while disconnected and after reconnect. |
| Immediate sibling transfer | PASS 3/3 | The same checks passed when moving the sibling immediately after the workspace switch. |
| Dock restore and yellow-button minimize with responsive daemon | PASS 2/2 | Portrait on 5fd54ba and landscape on 2e449c7 stayed minimized after SIGKILL. No matching record remained before the crash. |
| Same operator actions between SIGSTOP and SIGKILL | FAIL 2/2 | Both orientations retained a confirmed record despite the user's second minimize. Recovery reopened the same window. On landscape it became key at (1520,38,1904,1033). The control remained at (8,41,1496,932). |

On successful landscape cable trials, AppKit and the journal agreed on
the minimized window. The laptop controls stayed at (8,41,744,932)
and (760,41,744,932). The journal cleared and recovery exited before
reconnect. Both external windows returned to (1520,38,1904,1033).
They overlapped. Reachability does not guarantee separate tiling.

The regression test `minimize_requires_no_single_alternative_work_area_to_fit_the_tile`
failed with CornerPark before the fix. The new rule checks both dimensions
on each individual display and accepts exact fits. Independent review found
no new high or medium findings. The manual reproducer in d747183 keeps
the suspended failure visible. A manager hide and an unobserved restore
followed by a user minimize leave identical ownership evidence. Restoring
both histories overrides user intent in one. Skipping both strands the
manager-hidden window in the other. Keep the experiment opt-in pending
[#58](https://github.com/accolver/aerogrid/issues/58) and
[#8](https://github.com/accolver/aerogrid/issues/8).

Verification for [PR #57](https://github.com/accolver/aerogrid/pull/57)
used `cargo xtask check`, `cargo xtask security`, `cargo machete` and
`cargo xtask bundle-macos --release --out-dir "$PWD/target/ownership/min8"`.
All passed, including signing and link audits. Local security ran cargo-deny,
Semgrep and Gitleaks. CI covers cargo-audit and zizmor, unavailable locally.
Instrumented shell, config and IPC fuzz targets completed 25,000 runs each.
The release executable SHA-256 was
`1cff91f887ce70e6b8b7cdd20d9defd977396ae7c30328e484307de6d8928cc6`.
Native commands followed the [operator runbook](tests/e2e/macos/README.md)
using `unplug.py` and `reminimize.py` against that unchanged bundle.
Local evidence is under `target/ownership/evidence/`.

## Docking follow-up on 6519274

**Release blocked by [#8](https://github.com/accolver/aerogrid/issues/8).**
Release candidate `docking6` was built from
`6519274ded1ddd2935f2917e80bb10cf4e093d5b` plus the changes on
`fix/macos-docking-recovery`. The daemon SHA-256 was
`3bd506047b7611a2d36c67514dbfdf9a43cbefcc190b51984acfabe5627c53bc`.
The foreground disposable account ran macOS 27.2.1 (26B131), arm64.
The laptop at (0,0) was 1512×982 at 2×. The 270° portrait panel at
(1512,−137) was 1440×2560 at 1×. The landscape panel at (2952,0)
was 1920×1080 at 2×. A process-scoped arrangement restored the starting
layout after each trial. The isolated fixture bundle ID avoided
[#51](https://github.com/accolver/aerogrid/issues/51). Checks used private
configuration and IPC paths over SSH. The signed bundle stayed unchanged.

| Native check | Result | Evidence |
| --- | --- | --- |
| Connected `--multi` | PASS 3/3 | Nested layout, visible controls and six-window parking with original sizes. Two forced crashes per run. |
| Ordinary `--multi-unplug` | PASS 3/3 | Six hidden instances matched the WAL at (3431,1048). Each exposed one column, including widths 502 and 1424. Four original windows remained reachable per reconnect. |
| Full-height `--multi-unplug` | FAIL 0/1 on reconnect | Waiting for (1520,−99,1424,2513) before hiding exposed the failure. Both parked windows matched their WAL at (3431,1048), with widths 502 and 752. After recovery exited, reconnect moved one to (4871,2391,1424,2513), exposing one column. |
| Disconnected recovery | PASS 4/4 | Both hidden windows returned to (1520,30,1424,1050) on the remaining external display. They overlapped. Both controls stayed unchanged. WAL cleared and recovery exited before reconnect. |

Ran `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh` with
`--multi` followed by `--multi-unplug` three times. The extra trial ran a
test copy with an additional exact-frame observation before workspace 12,
now available via `AEROGRID_SETTLED_UNPLUG=1`. No tolerances changed.
Local evidence is under `target/native-evidence/docking-6519274/` including
per-trial logs, the failed journal snapshot and first inaccessible frame.

The old left-edge target used a width of 1424. AppKit shrank it to 502
and exposed 40 columns. A clear far-right edge makes x independent of
width. On display changes the candidate renews the journal before issuing
position requests. A verified smaller park can trigger one new target.
Moving a settled tall window to a shorter screen instead shrank it from
2513 to 1050 in three earlier builds, including both AX correction orders.
The candidate preserves that settled window's size on the original screen.
Moving and recovering a window after unplug did not prevent later replay.
There is no post-exit helper or additional permission request.

A separate AppKit process moved only its own windows. Moving from the
portrait panel to either exterior edge reduced the height to 949 on the
laptop or 1050 on the landscape panel. Nine intermediate paths also failed
to preserve height. AppKit reported AXPosition and AXSize as settable and
AXFrame as read-only. In three temporary display rearrangements, the
first main-queue action scheduled by the CoreGraphics begin notification
ran after the window had already shifted from x=4871 to x=2951.

### Physical notification timing

Two operator-assisted portrait cable cycles reproduced the replay using
only a standalone AppKit process and two test windows. AeroGrid was absent.
The first trial's control moved before the queued callback action, so it
does not establish a timing comparison. The second trial explicitly waited
for that action and delayed the control by at least one second.

In the ordered trial the first CoreGraphics begin notification arrived at
278763.133668 seconds of system uptime. The removal notification followed
38.6 ms later. The main-queue action scheduled at begin ran after removal,
when the window was already at (400,500,350,432). Before reconnect, fresh
AppKit reads showed the two windows at (120,182,600,450) and
(740,182,600,450). Two seconds after the third display returned, both
were at (4871,2391,1424,2513), with one column on the portrait display.
Neither timing prevented replay. This tests a queued AppKit action, not
a synchronous callback or a cross-process AX write. Both trials restored
the original layout and ended with zero layer-zero windows. Logs and
probe sources are in the local evidence folder under
`docking6/timing{2,3}.{log,m}`.

[Upstream parking](https://github.com/nikitabobko/AeroSpace/blob/1bca9751bc9ba24da7b7e068231ef4a54f89965f/Sources/AppBundle/tree/MacWindow.swift#L140-L173)
at both `a35cf19` and `1bca975` reads live width for left parking and
moves without resizing. [Layout refresh](https://github.com/nikitabobko/AeroSpace/blob/1bca9751bc9ba24da7b7e068231ef4a54f89965f/Sources/AppBundle/layout/refresh.swift#L165-L206)
revisits hidden windows. Its [termination handler](https://github.com/nikitabobko/AeroSpace/blob/1bca9751bc9ba24da7b7e068231ef4a54f89965f/Sources/AppBundle/util/appBundleUtil.swift#L26-L41)
runs inside the app. The live comparison below used the installed release.

Automated gates passed on the Mac with `cargo xtask check`,
`cargo xtask security`, `cargo machete` and
`cargo xtask bundle-macos --release --out-dir "$OUT"`. Security skipped
locally absent cargo-audit and zizmor. Instrumented shell, configuration
and IPC frame fuzz targets each completed 25,000 runs. Independent reviews
led to regressions for obsolete display epochs, interrupted journal writes,
superseded hides, and the virtual display fallback. Additional review
findings remain in [#52](https://github.com/accolver/aerogrid/issues/52),
[#53](https://github.com/accolver/aerogrid/issues/53) and
[#54](https://github.com/accolver/aerogrid/issues/54).

### Manual drag, minimize and zoom

Three more physical portrait cable cycles used four standalone AppKit
windows per cycle with AeroGrid absent. Each control received the same
programmatic move to the laptop after unplugging and no further treatment.
All three controls replayed at (4871,2391,1424,2513), exposing one column.
Each drag generated a native move notification. The probe checked native
minimize and zoom state, then measured the frames after reconnect.

| Cycle | Intervention | Reachable after reconnect |
| --- | --- | --- |
| 1 | Drag by the title bar on the laptop, minimize then restore, zoom then unzoom | FAIL for all three |
| 2 | Drag to the surviving landscape display or leave zoomed through reconnect | FAIL for both. Zoom cleared on reconnect. |
| 2 and 3 | Minimize on the laptop while disconnected, restore after reconnect | PASS 2/2 at (775,232,540,260). Needs restoration after reconnect. |
| 3 | Minimize at the parked corner before unplugging, restore while disconnected | FAIL. The parked corner replayed. |
| 3 | Minimize at the visible full-height frame before unplugging, restore while disconnected | PASS 1/1. The frame moved from the laptop back to (3440,−99,1424,2513) on the portrait display. |

The last case supports testing native minimization in place of parking
for oversized windows. It does not establish that minimization alone
caused the result. The pre-unplug frame was also different. The fixture
used its own AppKit methods. The follow-up below tests cross-process
minimization and SIGKILL separately from automatic restoration.
All three cycles restored the original display arrangement and ended with
zero layer-zero windows. Local sources and logs are under
`target/native-evidence/docking-6519274/docking6/drag{1,2,3}.{m,log}`.

### Managed drag and physical crash comparison

The signed docking6 binary matched the SHA-256 above. Each scenario ran
once in the disposable login. Physical cable prompts appeared in the
fixtures. Local scripts, logs and frames are in
`target/native-evidence/docking-6519274/docking6/compare/`.

* **PASS · managed drag** (`python3 -Bu compare.py d3`). With the original
  screen arrangement, dragging the right laptop tile by its title bar to
  the empty landscape display changed its AppKit frame from (760,41,744,932)
  to (1520,38,1904,1033). The other tile expanded to (8,41,1496,932).
  Both matched the expected work areas with 8-point gaps exactly. The
  CLI reported the same two native IDs on workspaces and monitors 1 and 2.
* **FAIL · official AeroSpace** (`python3 -Bu official.py o3`). A separate
  signed copy of 0.22.1-Beta (`381b3e2`) used a private config with
  workspace 12 assigned to monitor 2. Of four windows, the full-height
  portrait tile parked at (2951,2391,1424,2513). After unplug it was
  at (3431,1048,1126,941). We sent SIGKILL to the verified test server,
  confirmed exit and reconnected. It returned to (4871,2391,1424,2513)
  with one column visible. This release reproduced the failure in #8.
* **PASS · native minimize and assisted restore** (`python3 -Bu mini.py m1`).
  AeroGrid's `macos-native-minimize` minimized a visible portrait tile at
  (1520,−99,1424,2513) before unplug. AppKit confirmed miniaturization.
  We verified the watchdog, killed the daemon with SIGKILL and waited
  for exit. The window stayed minimized with no WAL entry, as expected
  for a user command. The fixture then called `deminiaturize` while
  disconnected. The frame was (1520,30,1424,1050) and became
  (3440,−99,1424,2513) on reconnect. The laptop control stayed unchanged.
  **Automatic restoration remains unverified.** A future implementation
  must distinguish manager-owned minimization from a user's own action.

Earlier setup attempts hit IPC directory permissions, fixture startup
timeout, incompatible upstream filtering flags and an incorrect workspace
assignment. These ended before any cable or crash step. Final cleanup
confirmed the original three-display arrangement, zero layer-zero windows,
no test managers, watchdog or fixtures and no outstanding test WAL.

### Experimental manager-owned minimization

The `min7` release candidate at `d931c07466454102a67910f3590836b133622f8e`
([PR #57](https://github.com/accolver/aerogrid/pull/57)) has daemon SHA-256
`d503c326d398d926f3a96b5cd2d2e308150d4b28b5e3e8176614958c247814ee`.
The trial targets a settled portrait tile taller than every surviving
work area. It does not address a wide landscape tile. The default
strategy stays unchanged. See the [manual runbook](tests/e2e/macos/README.md#operator-assisted-unplug-and-crash-recovery).

| Check | Status | Evidence |
| --- | --- | --- |
| Ownership and journal faults | PASS | The old implementation emitted CornerPark. The first implementation lost the confirmation on one failed write. The L4 test now verifies a stale generation, success, one failed write and two failed writes. Two failures retain pending intent. |
| Automated gates | PASS | `cargo xtask check`, `cargo xtask security`, `cargo machete`, release bundle signing and link verification, `python3 -B tests/e2e/macos/test_unplug.py`. Local security skipped absent cargo-audit and zizmor. Shell, config and IPC fuzz targets each ran 25,000 inputs with coverage instrumentation. |
| min2 native confirmation | FAIL | AppKit minimized but the immediate AX read missed the change. The WAL remained pending. No cable pull. |
| min3 settled unplug, SIGKILL and reconnect | PASS 3/3 | AppKit confirmed minimization and the WAL recorded ownership before transferring the second portrait tile. Both recovered windows overlapped at (1520,30,1424,1050) while disconnected and (3440,−99,1424,2513) on return. No helper remained before reconnect. The two laptop controls never moved. |
| min3 normal workspace switch | PASS 3/3 | Verified minimize, return to full portrait size and removal of the record. |
| Immediate transfer to the same application's other window | FAIL 4/4 on min3 | Height stopped at 1081 instead of 2513. The corner control passed. Extending the first deadline (min4) and releasing on the first AX confirmation (min5) each failed as well. See [#55](https://github.com/accolver/aerogrid/issues/55). |
| min7 immediate transfers | PASS 10/10 | After the workspace command, immediately transfer the sibling. Require the second tile at (1520,−99,1424,2513), AppKit miniaturization of the first and a confirmed recovery record. Each setup-only run exited cleanly before the cable prompt. |
| min7 physical unplug, SIGKILL, exit, reconnect | PASS 3/3 | Immediate transfers. Each trial restored the minimized tile and a corner-parked tile without intervention. Both laptop controls kept their exact frames. No stale journal, remaining helper or first-inaccessible sample. All 12 window observations reachable after reconnect. The recovered pair overlapped at the same coordinates as min3. |
| min7 workspace return | PASS 3/3 | Native unminimization, exact full-height frame and journal pruning. |

The physical runs launched `python3 -Bu tests/e2e/macos/unplug.py` with
private per-run directories, the staged app's MacOS directory and the
multi-display fixture. The disposable, experimental and rapid-transfer
flags were set for the final three trials. The setup-only and switch
probes are archived alongside the local logs. All test processes stopped,
the original three-display layout returned and the desktop was empty.

The first AX read can predate native minimization. The per-PID worker
now checks the result of a single write until confirmed or a 600 ms
polling budget expires. An in-flight AX call can take longer. The Brain
holds a competing transfer to the same screen for up to 200 ms after
confirmation, capped at 950 ms from the original hide. It recomputes
the layout using current state. A simulated retry cleared the previous
frame and bypassed the initial hold. The regression test now covers that
case and expiry without confirmation. No geometry tolerance changed.

One concurrent verification run hit an unrelated
[exec dispatcher timeout](https://github.com/accolver/aerogrid/issues/56).
Five targeted reruns and subsequent workspace checks passed unchanged.
Local evidence is under `target/native-evidence/docking-6519274/minimize/`.

Independent review identified the need to consume recovery authority
after worker shutdown and an Accessibility check, verify the minimized
attribute independently of geometry and retry a failed confirmation write.
The revised experiment passed static re-review. A crash during an
unconfirmed transition may still require manual restoration. External
re-minimization remains ambiguous. Keep [#8](https://github.com/accolver/aerogrid/issues/8)
open until unattended recovery is proven safe.

## Three physical displays

The disposable foreground Aqua login on an M4 Pro running macOS 27.2.1
(26B131) used an isolated TOML, socket and recovery journal. All displays
were extended, landscape and unrotated. Coordinates below are global
top-left logical points observed by the fixture in the original layout.

| Screen | Scale | Full frame | AppKit visible frame |
| --- | --- | --- | --- |
| Built-in, primary | 2× | 0, 0, 1512, 982 | 0, 33, 1512, 949 |
| External | 1× | 1512, 0, 2560, 1440 | 1512, 30, 2560, 1410 |
| External | 2× | 4072, 0, 1920, 1080 | 4072, 30, 1920, 1050 |

Temporary CoreGraphics configurations also placed the 1× panel at
(−2560, 0), above the laptop at (0, −1440), and at (0, 0) as primary
with the laptop at (−1512, 0). The helper used application-lifetime
changes. Separate probes verified the original positions after exit.

### Failures and fixes

The baseline signed release `eb7b226` completed eight consecutive original
layout trials before trial nine stopped during tile placement. A native
tile on the third display measured 948×944 instead of 948×1033. Other
arrangements exposed additional failures.

| Finding | Evidence and resolution |
| --- | --- |
| Medium · incorrect AppKit indices | With the external display to the left, CLI reported 1,2,3 instead of AppKit’s 2,1,3. `0fe753a` carries each screen's original one-based index through spatial sorting and refresh. The regression reorders identical model names with unchanged geometry. |
| High · hidden window exposed | A window parked at (1511,950) extended 743 points onto the right-hand display. `ad243c9` checks the final frame against every full display before committing the journal and chooses a clear edge. |
| High · stacked screen clamp | Moving a 1268×1393 window above a shorter laptop to its lower edge left the window at (−1267,33) with height 949. The first fallback still caused resizing. `45980ac` uses an unobstructed source upper corner when both lower anchors are blocked. |
| High · short transfer | AppKit traces showed repeated height 944 at y=38, the previous screen’s 982-point bottom, before the destination screen update. `4e11018` defers the existing single retry for an undersized macOS multi-screen readback at the requested origin. A queued stale echo found during independent review reproduced a missed retry. Only newer observations can cancel it. |

Independent design and implementation reviews covered AppKit order, side
Docks, Zoom, title-bar offsets, visible controls, WAL consistency and
out-of-order geometry reports. Focused regressions failed before the fixes.
The tests include simulated deadlines, late convergence, hiding and
persistent constraints. The final release used the production sources at
`4e11018`, harness `b7fb24e`, daemon SHA-256
`1220340788923941b47cdd6dcd60f8c3998608327493daad5f1d7c7676347b83`.
See [draft PR #5](https://github.com/accolver/aerogrid/pull/5).

### Native results

**PASS · 10/10 complete fixed-layout runs.** The final candidate ran
`AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --multi`
seven times in the original layout and once per alternate arrangement.
Each run moved a six-window grid with an overlapping accordion child
through screens 1→2→3→2→1→3→1. Native frames, per-screen placement,
8-point gaps, focus, workspace assignment and AppKit indices agreed.

**PASS · 20/20 forced crashes.** Each run crashed once with four windows
parked and two visible controls, then again with all six parked. Across
the ten runs, all 100 parked instances returned to exact original frames
and the 20 visible controls matched their pre-crash frames. Every trial
verified the watchdog, actual SIGKILL exit, journal removal and clean
shutdown. The WAL matched fixture PIDs, IDs, monitor work areas and
parked positions. No parked frame exposed more than one column on the
combined desktop. These counts exclude earlier candidates and hot-plug.

### Physical disconnection

On `eb7b226`, removing the 1× display left both windows on the other
screens reachable. The 2× external moved from x=4072 to x=1512 and back.
Both native IDs, keyboard focus and CLI focus survived the round trip.

**FAIL · reconnect after a crash.** In a separate trial the removed panel
held one visible and one parked window. With the panel disconnected, the
watchdog recovered after SIGKILL, all four title bars were reachable and
the WAL disappeared. After reconnection the original hidden window was
observed again at (4071,1408), its old parked position. The test verified
four IDs but that alone missed the stranding. Do not count this as
successful end-to-end recovery.

**High · reproduced on the final release.** The stricter
`AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --multi-unplug`
regression (`34597f2`) failed as intended on the observed fault. It verified
the journaled window and one-column exposure before disconnect. Two
separate problems followed.

1. While disconnected, the newly parked window actually measured
   (−462,950,502,941) while its WAL target was (−2543,950). This leaves a
   40-point strip. The observed width had changed since the plan.
2. After SIGKILL that window returned to (1512,30,1920,952). The other
   three visible frames stayed unchanged, the journal cleared, and the
   daemon, recovery app and watchdog were gone before the reconnect prompt.
   After reconnect the originally hidden window moved from (760,41,752,941)
   to (4071,1408,2544,944). Only one column intersected the desktop. The
   fixture detected the inaccessible window and failed. Both observations
   are consistent with the system or application restoring per-display
   positions. The precise source of the later move is unconfirmed.

Both runs left the desktop empty after fixture cleanup. The original
display positions and scales were verified again. **Do not sign off
v1.0 for docking workflows.** Recovery with a static topology passed.
A successful recovery while disconnected cannot guarantee reachability
after a later display change. Persistent workspace reassignment during a
live primary switch, side-Dock behavior and multi-display sleep remain open.

### Verification

- `cargo xtask check`, `cargo xtask security`, `cargo machete` and
  `cargo xtask bundle-macos --release --out-dir <stage>` passed locally.
  The release audit included linkage and inside-out signing. The security
  gate reported cargo-audit and zizmor unavailable locally.
- `cargo xtask diff-oracle --rust-only` passed 13 cases and three allowlist
  entries. `cargo xtask diff-oracle --upstream-dir <a35cf19>` was blocked
  by the Command Line Tools SDK missing Xcode’s SwiftUIMacros plugin.
- The three LLVM coverage-instrumented libFuzzer targets ran 25,000 inputs
  each with `-max_len=4096 -timeout=10` without a reported crash. This was
  a short smoke run without AddressSanitizer.
- Native logs and sanitized geometry snapshots were kept outside Git.
  No latency or energy claims are inferred from the functional tests.

## Sleep, keyboard and workspace stress

The [fullscreen candidate](#fullscreen-candidate-results) stayed signed and
unchanged on the same single-display M4 Pro. The SSH harness used the
foreground disposable Aqua login, temporary TOML and private state. The
interactive probes used a temporary AppKit fixture with instructions and
notification counters. No system-wide keyboard monitoring was enabled.

**Sleep and wake PASS for one observed cycle.** With one visible tile and one
parked sibling on another workspace, `pmset sleepnow` produced workspace and
display sleep notifications, screen lock, display and system wake and unlock.
After the tester clicked the fixture, the server PID, workspace 2, both exact
frames, journal identity and corner placement matched. AppKit and CLI focus
agreed after that click. Focus immediately before the click was unmeasured.

A subsequent workspace round trip failed a supplemental assertion requiring
the parked window to retain its old width. Visiting workspace 1 expanded
that window from 888 to 1784 points as the sole tile. It then parked at the
same (1799,1137) origin with its new width. A control without sleep reproduced
the change, restored both tiles on workspace 2 and drained the journal.
The original combined script did not pass end to end.

### Built-in keyboard follow-up

**Physical shortcuts PASS for the tested sequence on b2f073e.** The tester
used the built-in US keyboard. AeroSpace was absent. With permission, we
temporarily quit Mouseless in the other login and Raycast in the test
login. Both active keyboard handlers disappeared from the event tap list.
The standalone AppKit field received J and Space in order and Carbon
delivered Option–Shift–J.

A fresh daemon with private bindings then emitted nine ordered
`binding-triggered` events following the initial workspace snapshot.
Option–Shift–J and K moved focus right and left in both AppKit and the CLI.
Option–Shift–V stacked the two tiles vertically and B restored the exact
side-by-side frames. Option–Shift–S entered service mode. Escape fired in
service mode and returned to main. Command–H with `cmd-h = []` fired
without an AppKit hide notification. Both tiles remained visible and
the next J moved focus right. The two-second hold prompt for Option–Shift–R
produced one event and one 16-point width increase. Balancing restored the
tiles. See the [dedicated repeat trial](#continuous-key-repeat) below.

| Active keyboard utilities | Option–Shift–J outcome |
|---|---|
| Both temporarily stopped | PASS twice in the full sequence |
| Test Raycast reopened | PASS once with a new daemon |
| Mouseless also reopened | PASS once with a new daemon |

Both utilities returned to their original accounts and both handlers were
visible again. The other login's Raycast stayed open throughout. The last
two checks each verified a main-mode binding event and matching rightward
focus. All three sessions shut down cleanly. The initial failure did not
recur after restarting the utilities. This does not establish which utility,
if either, caused it. No configuration or daemon changes were made.

**Earlier blocked attempts.** The tester reported getting stuck at
Option–Shift–J. Rightward focus did not converge in 90 seconds. A separate
`trigger-binding --mode main alt-shift-j` control moved native and CLI focus
correctly. A second process registering the same Carbon shortcut does not
establish whether AeroGrid registered it, since AeroGrid uses nonexclusive
registration. The guided retry saw the initial subscription event, no
`binding-triggered` event, no matching J in the fixture's local key handler
and no secure input at the checkpoints. Both J and the alternate
Control–Option–Command–Y prompt expired without confirmed physical input
during the retry. Physical delivery, repeat and empty-binding suppression
remain open. No shortcut implementation change was justified by this evidence.

**Guided follow-up on the same binary.** The tester confirmed Space and
Option–Shift–J on the US layout. The temporary fixture recorded neither
key locally and the connected subscriber received no binding event. With
AeroGrid stopped, a standalone AppKit control received Start and both Skip
button actions. Installing the Carbon handler and registering Option–Shift–J
both returned success, but no callback was observed. A second standalone
control with an editable field received one local key-down (Space) and
modifier changes. The expected J followed by Space was absent. The control
recorded only test outcomes and counts, without saving field contents.

A fresh daemon and temporary bindings then exercised prompts for Space, J,
Option–Shift–J, Option–Shift–V, Control–Option–Command–Y and Option–Shift–S.
All six ended with Skip. The subscriber received its initial workspace
snapshot and zero binding events. The CLI control still moved focus and
shutdown was clean. These observations do not isolate a daemon defect.
The built-in keyboard follow-up above supersedes this initial result.

### Default resize step

**PASS for the embedded configuration and native layout.** The config
test checked the signed resize amounts on all five profiles. The daemon
smoke test read both embedded bindings over IPC with an empty temporary
home and the mock backend. Both tests failed on the earlier 50-unit step.

For the native trial, the authorized eb7b226 release loaded a byte-identical
copy of the updated [default TOML](crates/aero-config/default-config.toml)
from a temporary file. With two AppKit windows, `trigger-binding --mode
main alt-equal` changed the widths from 900/900 to 1000/800 points.
`alt-minus` returned them to 900/900. Reloading custom steps of +50 and
−25 produced 950/850 and then 925/875. Each check required exact frames,
the same native IDs and the same key window. The trial used CLI binding
dispatch. Physical repeat was tested separately below.

### Continuous key repeat

**PASS on [eb7b226](https://github.com/accolver/aerogrid/commit/eb7b226).**
The separately staged release daemon had SHA-256
`5f96c286479f5a8b15e4c52833ed33dcdc13c23871f235bc838a6d7fb9601ee1`.
The tester granted Accessibility to that build in the disposable account.
All trials used the same signature and built-in US keyboard. Both Raycast
and Mouseless had been restored. Only single relative resize bindings
repeat. This is an intentional [macOS extension](TDD.md#13-upstream-aerospace-practices-preserved-vs-intentional-divergence-allowlist).

| Input with two balanced 888-point windows | Binding events | Final left / right widths |
|---|---:|---:|
| Hold Option–Shift–R | 37 | 1036 / 740 |
| Hold Option–Shift–Right Arrow | 37 | 1036 / 740 |
| Brief Option–Shift–R tap | 1 | 892 / 884 |
| Switch to service mode while holding Option–Shift–R | 5 | 908 / 868 |
| Release only Shift during Option–Shift–Right Arrow | 24 | 984 / 792 |

Temporary guided probes `rep12.py` and `stop12.py` used the daily harness,
`resize width +4`, a verified live subscription and fresh AppKit frames.
Each of the first two holds received a release cue after three seconds.
The divider moved 148 points in each trial, with the eight-point gap unchanged. No additional dispatch
arrived after the mode switch. The modifier trial stabilized before the
end of the hold. Each trial restored balanced frames and the sessions
shut down cleanly. Counts include human reaction time. They do not measure
latency from physical release or promise an exact rate.

The initial regression caught unconditional repeat eligibility. Tests now
cover five synthesized profiles, exact simulated resize geometry, duplicate,
canceled and expired ticks, stale mode and registration, lock handling and
stale timers. Independent review identified an overflow case where a repeat
evicted a session lock. The new FIFO test failed before the fix and passed
afterward. The reviewer verified the fix and the additional cancellation tests.

Local checks passed with `cargo xtask check`, `cargo xtask security`,
`cargo machete`, `cargo xtask diff-oracle --rust-only` and
`cargo xtask bundle-macos --release --out-dir "$STAGE"`. The three seeded
coverage-guided fuzz targets completed 25,000 runs each without a crash.
The local Swift comparison requires full Xcode. The installed Command Line
Tools lack SwiftUIMacros. The [CI Swift job](https://github.com/accolver/aerogrid/actions/runs/49581423288/job/152673765338)
was queued when these results were recorded. Local security checks skipped
cargo-audit and zizmor, which passed in the [CI security run](https://github.com/accolver/aerogrid/actions/runs/49581423311).

The [native runbook](tests/e2e/macos/README.md) passed on the same signed
build. The hosted probe verified two native IDs and independent withdrawal.
Ten runs of `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh`
restored both original frames after SIGKILL in every trial. Two more runs
with `--daily` passed 14/14 groups each. The final desktop check found no
test windows or processes. The daemon hash matched the staged build.

**Original failure on b2f073e.** The built-in keyboard and US layout
were unchanged. Raycast and Mouseless remained running. With two balanced
tiles, the temporary main-mode bindings `alt-shift-r` and `alt-shift-right`
each ran `resize width +4`. The fixture displayed a release cue three seconds
after the first binding event and sampled frames for two more seconds.
The daemon trial did not measure physical release times.

| Native check | Observed result |
|---|---|
| Plain Right Arrow in AppKit | One down, 106 repeat events and one up in 3.928 s. First repeat after 417 ms, median interval 33.3 ms. |
| Option–Shift–R | One binding event, one four-point resize. |
| Option–Shift–Right Arrow | One binding event, one four-point resize. |
| Same arrow chord registered directly in a temporary Carbon app with AeroGrid stopped | The first attempt timed out without input. The retry measured 3.845 s from press to release with no intervening press. |

Both AeroGrid trials changed the widths from 888/888 to 892/884 points,
kept the eight-point gap and returned to 888/888 after balancing. The
subscription and native frames agreed. Both test apps exited cleanly.

The [original Carbon handler](https://github.com/accolver/aerogrid/blob/b2f073e/crates/aero-backend-macos/src/native/carbon.rs)
dispatched on hotkey press without scheduling additional commands while held. The standalone result explains the single dispatch on this Mac.
The pinned upstream source also uses a key-down handler. No live upstream
comparison was performed for this test, so parity remains undetermined.

### Workspace stress

**Stress PASS.** Run
`AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --stress`
with [18fa105](https://github.com/accolver/aerogrid/commit/18fa105).
The final run verified 1,040 transitions plus the initial subscription
snapshot, including event type, previous and current workspace. All 20
batches converged to the original two native IDs and exact frames with
matching AppKit and CLI focus. Each batch included a separately observed
park and return, CLI mode changes, 8→24→8 point horizontal gaps and an
invalid reload that preserved 24 points. Only batch boundaries and explicit
parking checks sampled native geometry. Shutdown left no journal or test process.

An earlier probe incorrectly required deletion of the running journal.
The captured snapshot had zero entries. The test checks for no outstanding
entries while running and requires deletion at shutdown. The first full
exploratory run also reported zero leaked bytes via `leaks` after 20 batches.
Independent review prompted convergence checks before reload and complete
event tuple validation. `cargo xtask check`, `cargo xtask security` and
`cargo machete` passed after the final test edit.

**Rapid-switch crash checks PASS, 10/10.** A supplemental
`python3 -Bu burstcrash.py "$work"` probe used the daily session and
launched a fresh daemon and fixture per trial. After 12 rapid round trips,
it checked both journaled corners, the watchdog child and server identity.
Five SIGKILLs while parked left two entries each at the first post-exit
sample. Five more followed a return command without waiting for convergence.
All five of those samples already contained zero entries, so they cannot
establish a crash mid-write. Each exit was −9. All 20 windows matched the
original native IDs and exact frames with no journal and clean teardown.
Observed kill through two fresh matching samples took 323–333 ms while
parked and 224–226 ms after return, including polling. Private logs and
snapshots were retained outside Git.

## Native lifecycle follow-up

On the same isolated Apple M4 Pro and PR #4 binary, 12 cycles of launching,
tiling and terminating an additional two-window app left exactly the original
two native IDs each time. Three more refused-restore trials with the
[extended fixture](https://github.com/accolver/aerogrid/commit/3bd97a1) recorded
two move and two resize notifications for the parked control. Its move count
advanced to three on unhide and remained three through watchdog replay,
manual refusal and retry. No further resize notifications occurred. This
covers changes reported by AppKit, not every possible compositor event.

**Native fullscreen ordering FAIL on f238c12.** With four equal tiles A, B,
C, D, focus A then B. After B enters and exits native fullscreen, AeroGrid
produced A, C, D, B. The focused window moved from x=458 to x=1350 in an
1800-point workspace. The pinned AeroSpace source in
[MacWindow.swift](https://github.com/nikitabobko/AeroSpace/blob/a35cf19/Sources/AppBundle/tree/MacWindow.swift#L222-L257)
reinserts B after the remaining most recently used tile A. In the two-window
case that same rule puts a returning left window on the right. That behavior
is expected.

The daemon previously appended every tiled return at the root. The
[macOS change](https://github.com/accolver/aerogrid/commit/b2f073e)
uses the live tiling tree when handling notifications, reconciliation and
command completion. The four-tile L4 test failed before the fix and passed
afterward. Independent review identified an intervening floating focus case,
also reproduced before correction, and empty branches during traversal.
The targeted command was `cargo test -p aero-daemon --test l4_adversarial macos_fullscreen_exit`.

The separately staged release daemon SHA-256 is
`a6fe9a76a73a58cecf69cab0213dc431bc02ffae2c7e812316d6ca38b112ef48`.
The initial `--lifecycle` launch exited 2 because the new signature lacked
Accessibility trust. After manual authorization, I verified the unchanged hash
and strict signature in the disposable foreground session.

### Fullscreen candidate results

**Native fullscreen ordering PASS, 2/2.** The [fixed daemon](https://github.com/accolver/aerogrid/commit/b2f073e)
passed both [lifecycle runs](tests/e2e/macos/lifecycle.py) on the M4 Pro, macOS
27.2.1, one 1800 × 1169 point display at 2× with work area (0,39,1800,1130).
B returned after A. All four original frames and workspace memberships matched.
AppKit and CLI focus agreed. Only B reported entry and exit callbacks. The
two lifecycle runs also completed 24 launch and termination cycles with no
stale or lost window IDs.

| Same signed release daemon | Result | Evidence |
|---|---|---|
| WindowServer | PASS | The adapter saw both AppKit IDs and independent withdrawal of one. |
| Everyday | PASS | 14/14 twice, including the nested overlapping grid and exact gap changes through zero. |
| Strict recovery | PASS | 10/10 forced crashes. Independent replay of saved evidence matched all 20 fixture IDs, PIDs, original and restored rectangles, journal targets (1799,1137), 8-point inner gaps and workspace events 1 then 2. The harness required the watchdog, exit −9 and journal removal. |
| Refused restore | PASS | 3/3 with post-exit refusals, byte-preserved evidence and exact retry. No extra control move or resize notifications. |
| Stalled unhide | PASS | 3/3 including damaged copies, responsive controls, journal retention through SIGKILL and exact restoration. |
| Partial replay | PASS | Three trials with [0c405eb](https://github.com/accolver/aerogrid/commit/0c405eb). A 40-point user move survived all phases. The stopped process produced two failures and two visible skips, then retry skipped all four visible windows and cleared the private journal. After termination two stale PID and two visible skips were recorded. |
| Identity faults | PASS | One supplemental run used WalDocument::seal on private copies of a real four-entry fixture journal. Unknown boot identity preserved all four entries. Zero process start time gave two failures and two visible skips. Incrementing the recorded start time by one gave two stale skips and two visible skips. No user frame or notification counter changed. This simulates a mismatch, not actual kernel PID reuse. |
| Accessibility denial | PASS | A direct SSH launch of the inner executable with --recover-only and --no-ax-prompt returned 2, reported two failures and left a private journal byte-identical. LaunchServices trust remained enabled. |
| CLI timing | PASS | 200 launches per command. Median and nearest-rank p95 were 2.09 and 3.24 ms for list-modes --current, 2.88 and 3.90 ms for workspace 2. Both p95 results met the <5 ms target. |
| Existing journal write failure | PASS | [Three final runs](https://github.com/accolver/aerogrid/commit/d270391) denied file creation only in a private journal directory. Ten observations per run preserved the bytes, frames and counters. Restoring writes allowed a newer two-entry journal. After return only the hidden sibling remained recorded. The replay phases also passed in each run. |
| Auxiliary windows | PASS | [Two final lifecycle runs](https://github.com/accolver/aerogrid/commit/eefccf8) confirmed a visible attached sheet and popover left only two tiles. A utility panel was independently identified as floating. No tile moved or resized during any presentation or dismissal. Fullscreen and churn passed again in both runs. |
| Real application | PASS | Two private disposable TextEdit documents and two fixture windows tiled as a four-column row. Independent WindowServer bounds for both documents matched, parked, then returned exactly. Only the test documents and the newly launched instance were closed. |
| Hung application | PASS | A second process gained verified focus and resized by 64 points in about 140 ms while the first remained stopped. Both pairs balanced after resume. Single supplemental trial, including command and polling overhead. |

**Timing and memory.** Ten separate timed trials on the same binary measured median
startup through two stable tiled observations at 926 ms, command through observed
parking at 117 ms and SIGKILL request through exact frames and absent journal at
236 ms (229–346 ms). These are observed completion times including 100 ms polling,
not internal processing times. The timed trials supplement the strict ten above.

Process CPU time divided by elapsed time over 90 seconds measured 0.0885% with
two windows and 0.0887% empty. Both samples met the 0.1% threshold. With 0.01 s
CPU resolution and earlier over-budget runs, more sampling is warranted.
Physical footprint was 13.8 MB in each vmmap summary. A single macOS leaks scan
reported zero leaked bytes. Neither measurement replaces a direct private-memory
measurement or the 24-hour soak.

Independent reviews of the replay and auxiliary tests prompted a post-return
journal check and stricter control move and resize assertions. The local gates
passed again after these edits. The daemon was unchanged throughout these trials.

Run the commands in [release commands and evidence](#release-commands-and-evidence)
against the new staging directory, plus `--lifecycle` and `--partial-replay` as
described in the [runbook](tests/e2e/macos/README.md). Local evidence is stored
under `target/native-evidence/fullscreen`. The supplemental local probes were
`metrics.py`, `timing.py`, `hung.py`, `documents.py` with `bounds.swift`, and
`identity_check.py` with `identity.rs`. The denied direct launch used
`--recover-only --no-ax-prompt` with a private socket, copied journal and status file.
The supplemental scripts are outside the committed harness. Do not publish the raw logs.


### Local verification of the fullscreen change

`cargo xtask check`, `cargo xtask security` with installed tools, and
`cargo machete` passed. The release bundle passed signature and linkage audits.
Using the local Apple Silicon Rust compiler, I built the repository's three
libFuzzer targets in a temporary copy against the working crates with LLVM
sancov-module, level 3, inline 8-bit counters, PC tables and comparison tracing.
After 25,000 seeded warmup runs per target, `-max_total_time=60 -max_len=4096 -timeout=10`
completed 420,646 shell parser, 319,293 config parser and 900,547 IPC frame
iterations without a reported crash. This short coverage-guided run used no
address sanitizer and does not close the extended fuzz or soak gates.

## PR #4 release build

Tested [f238c12](https://github.com/accolver/aerogrid/commit/f238c12c7153e190cb39e13077318ada5522d4e1)
on Apple M4 Pro, macOS 27.2.1 (26B131), one 1800 × 1169 display at 2×.
The foreground disposable login used private configuration, socket and journal paths.
The release daemon SHA-256 was `204fee7f9d3ee07929eaa46c6f7f46ee9a539bbb73b1b0d8541b3af03f7b1beb`.
The CLI, watchdog and daemon matched the staged copies. The signed app stayed unchanged
after manual authorization. [PR #5](https://github.com/accolver/aerogrid/pull/5) adds harness changes only.

| Check | Result | Observation |
|---|---|---|
| WindowServer | PASS | Both native IDs found. First withdrew while the other stayed visible. Repeated from private state after a temporary-directory sandbox warning. |
| Refused restore | PASS | 3/3 using [d7d2712](https://github.com/accolver/aerogrid/commit/d7d2712b135713d2b78754687f66f2a57bcfa5cf). Each trial observed new refusals in all three phases and successful retry. |
| Strict SIGKILL | PASS | 10/10. Independently checked native ID and PID pairs, subscription events for 1 and 2, journal targets and restore rectangles, and exact restoration of 20/20 windows. No manual intervention, remaining journals or stranded fixtures. |
| Everyday suite | PASS | 14/14 twice, including nested accordions, focus, tiling, reload, minimize and graceful exit. |
| Local gates | PASS | Eight focused recovery tests, workspace checks, security with installed tools, machete, release packaging and Rust oracle (13 cases). [Swift comparison passed on CI for d7d2712](https://github.com/accolver/aerogrid/actions/runs/49564979030/job/152614595045). |

### Live gap reloads

The grid group passed in an additional 14/14 everyday run. A final focused
rerun also verified exact original frame restoration after review. The four
native IDs stayed fixed. In the first focused run on a (0,39,1800,1130)
work area, horizontal and vertical gaps changed from 8 to 24 and 16 points,
with left/top/right/bottom margins of 12/14/18/20. Removing just the inner gaps
left 8-point margins. With all six values zero, both rows met at x=900 and
both columns met at y=604 with no gap or overlap. The outer bounds ran from
(0,39) to (1800,1168), including the platform's separate one-point bottom
reservation. All changes used temporary TOML and live reload.

### Refusal evidence

All three trials yielded the same observations. Both windows started at (8,47,888,1023)
and (904,47,888,1023). The journal recorded matching native handles, fixture PID
and original frames. Both parked at (1799,1047). Each control returned exactly
to its saved frame before the crash. In the first run the target returned to
(8,47,888,1023) and the control remained at (904,47,888,1023).

| Checkpoint | Total refused writes | After daemon exit | Journal |
|---|---:|---:|---|
| Armed | 0 | 0 | Sequence 1, both windows |
| Before SIGKILL | 2 | 0 | Sequence 2, only the refused target |
| Watchdog finished | 3 | 1 | Byte-identical to pre-kill |
| Manual attempt | 4 | 2 | Byte-identical, one failure and zero restores |
| Obstruction removed and retried | 4 | 2 | Absent, one restoration and zero failures |

The pre-kill counters come from the last frame sample. A watchdog that writes
before the post-exit marker appears could cause an inconclusive failure. The
test requires fresh post-exit evidence and never counts that case as success.

### Other recovery faults and release performance

- **Stalled unhide PASS, 3/3** on [4612d76](https://github.com/accolver/aerogrid/commit/4612d76). Four Cocoa windows across two PIDs. Truncated and checksum-invalid private copies produced distinct verification errors, zero recovery counts and no byte changes. With one process stopped, two fresh reports showed the responsive pair at its original frames. Only the stopped pair remained journaled through SIGKILL. On resume all four frames matched exactly and the journal disappeared. An earlier single-client probe also passed 3/3. A queued AX write may complete after resume. Sampling cannot establish continuous immobility between reports.
- **Startup refusal PASS, 1/1.** A local extension of the refusal trial relaunched the same bundle on the private socket with one unresolved entry. Startup reported incomplete recovery, exited and left the journal byte-identical. The refusal count rose from four to five. Removing the obstruction allowed recovery. The work area in this later run extended to y=1169, with the expected parked y=1137.
- **Write obstruction PASS, 1/1.** A directory at the private WAL destination blocked replacement. Both frames stayed visible in five consecutive checks after switching. Removing the obstruction allowed normal parking and return. This case did not exercise disk exhaustion or an existing valid journal.
- **Shutdown handoff PASS, 3/3 sampled outcomes.** With the fixture stopped during workspace return, SIGTERM led to SIGABRT as designed for the 1200 ms worker deadline. The WAL survived process exit. Resuming the fixture led to exact automatic recovery and cleanup. Two timed repetitions verified the watchdog child, measured 1.213 and 1.215 seconds to termination and checked four further observation pairs for late parking. The exact instant of watchdog launch relative to kernel termination was not instrumented.
- **CLI PASS.** On the same release build with two fixtures, 200 fresh processes per query gave median and nearest-rank p95 of 2.45 and 4.35 ms for `list-modes --current`, 2.93 and 3.34 ms for `workspace 2`. Each switch was followed by an untimed return. Both met the <5 ms p95 budget. This measures CLI completion, not native convergence.
- **Idle CPU FAIL.** Two 60-second samples using process CPU time divided by elapsed time gave 0.116% with two windows and 0.149% empty versus <0.1%. CPU time resolution was 0.01 seconds. Physical footprint was 13.8 MB in both vmmap summaries. Direct private memory and long-term growth remain unverified.

Independent review prompted fresh control samples, immediate failure on missing or malformed journal reads during unhide, and distinct refusal evidence per attempt. The native tests above exercised those checks. No production code changed. Daily-driver sign-off remains open.

### Release commands and evidence

Run the desktop commands only in the [isolated session](tests/e2e/macos/README.md).
The staged directory is supplied through `AEROSPACE_E2E_APP_DIR`. Local evidence
is under `target/native-evidence/pr4` and excluded from Git.

```sh
cargo xtask bundle-macos --release --out-dir "$STAGE"
cargo test -p aero-backend-macos -p aero-daemon recovery_evidence
cargo xtask check
cargo xtask security
cargo machete
cargo xtask diff-oracle --rust-only
cargo build --locked -p aero-backend-macos --example observe_fixture
bash tests/e2e/macos/build_fixture.sh "$work"
python3 -B tests/e2e/macos/hosted.py "$work/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" ./observe_fixture
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --refused-restore
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --stalled-unhide
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --daily
```

The private archive includes the supplemental scripts and logs. With a freshly built fixture
and `PYTHONPATH=tests/e2e`, invocations included `python3 -Bu probe.py "$work" perf`,
`python3 -Bu writefail.py "$work"` and `python3 -Bu handoff2.py "$work" stall`.
The startup probe used the same arguments as refused_restore.py. These local probes are
separate from the committed, repeatable harness modes.

## Historical results · PR #3 debug build (2026-12-14)

The remaining sections describe earlier builds. See the [current checklist](MACOS_TODO.md)
for outstanding recovery, hardware and performance work.

**The revised debug build passed 10/10 strict crash trials and 14/14 everyday groups twice.** All 20 windows returned to their exact pre-switch frames without intervention. Daily-driver sign-off remains open because idle CPU exceeded budget, recovery risks need further investigation and physical hotkeys and lifecycle cases remain unverified.

## Parking fix and current status

The everyday suite landed in `97d9503`. Candidate `14195177b561a71e47165ee834c11d8d14de8617` changes macOS parking. The results below this section describe the original daemon unless specified otherwise.

AppKit kept a 32-point title bar within the work area. The old planner allowed one point vertically. A regression test reproduced the 31-point discrepancy before the fix. The new planner measures the standard title bar at startup and accounts for it before journaling. The fixture independently measures its own window chrome. The journal must match the expected position exactly and observed frames retain the one-point tolerance. Replaying saved observations rejected the old journal and a two-point displacement. Custom window chrome remains unverified. TDD §1.3 records the divergence.

| Candidate check | Result | Evidence |
|---|---|---|
| `cargo xtask check` | PASS | 269 tests in each configuration, formatting, Clippy, dependency checks, built-in SAST and doc tests |
| `cargo xtask security` and `cargo machete` | PASS | Temporary tool prefix on PATH. Duplicate dependency warnings. cargo-audit and zizmor unavailable. |
| `cargo xtask diff-oracle --rust-only` | PASS | 13 scenarios |
| `cargo xtask bundle-macos --out-dir "$D/candidate"` | PASS | Separately staged signed build. Daemon SHA-256 `3ba868deb0f8fbc85ca7c11c82859b684fd7e67f0c987a4e64655b69bc7b3ccc` |
| macOS CI | PASS | [Verify](https://github.com/accolver/aerogrid/actions/runs/49481324979/job/152325479393) and [AppKit](https://github.com/accolver/aerogrid/actions/runs/49481325003/job/152325268405) |
| Swift differential comparison | PASS | [macOS CI on 0c8e143](https://github.com/accolver/aerogrid/actions/runs/49481903340/job/152327375284), same application code |
| Accessibility denial and approval | PASS | Initial attempts exited before adoption. A manual grant for this specific signed copy enabled subsequent launches. No rebuild or re-signing. |
| Strict recovery | PASS | 10/10 consecutive authorized trials. Journal and actual AppKit coordinates matched at (1799,1047) for all 20 windows. |
| Everyday suite | PASS | Two consecutive passes of all 14 groups listed below, including the six-window grid with an overlapping child and strict parking. |
| Rapid workspace changes and crash on return | PASS | Three additional runs of 25 round trips each. In each run both frames converged, strict parking passed, then SIGKILL immediately after the return command left both frames restored and no WAL. This does not establish whether the AX worker was still in flight. |
| Idle CPU | FAIL | Ten one-second top samples after the initial reading, two stable fixtures. Mean 0.38% against <0.1%. Debug build only. Memory column 13 MB, private resident size unavailable. |
| CLI workspace 2 | PASS | 100 timed calls interleaved with returns to workspace 1. Median 3.21 ms and nearest-rank p95 4.83 ms against <5 ms. Both frames matched after 200 commands. |
| CLI list-modes --current | FAIL | Three 100-call samples with p95 7.08, 6.43 and 8.50 ms against the general 5 ms goal. Includes Python process launch and output capture. |

The signed app directory was exported as `AEROSPACE_E2E_APP_DIR`. The strict and daily commands below ran with the disposable flag. A separate observer captured the reports, subscription events and journal before cleanup. Independent replay checked PID and native ID pairs, WAL restore rectangles, the exact corner, events for workspaces 1 and 2, final visibility and exact frame equality. Each harness run verified the watchdog child, socket peer, kernel exit status −9 and absent journal after recovery. No stranded windows, remaining manager, watchdog or fixture were detected. No isolated kill-to-restore timing was collected for the revised build.

Private evidence is retained under `target/native-evidence/titlebar` (run02 and run3 through run11, daily1.log and daily2.log). Additional local probes used `PYTHONPATH=tests/e2e python3 -Bu <probe>.py "$work"` with a new fixture directory per invocation. The archive includes burst.py, switch.py, sample.py and their logs. The rapid-return probe cannot exclude a transient displacement between fixture samples.

Independent design and code reviews of the parking change found no critical or high issues remaining in that change. The earlier recovery risks below remain open.

## Original build scope and environment

- GitHub main and local source both resolved to `563f1e40be5a8597300b2df4d2a5b5b8f1eb7b5e`. Validation branch `validation/macos-native` in a separate local clone. [Draft PR #3](https://github.com/accolver/aerogrid/pull/3). Initial report commit `9ae149adcdc4086c3c89011efe88a927ff7b054f` adds documentation only. Its source and lockfile match the tested main commit.
- Apple M4 Pro, arm64, macOS 27.2.1 (26B131). The isolated Aqua session reported one 1800 × 1169 point display at 2×, with AppKit visible frame (0, 90, 1800, 1040). The initial sandbox had exposed zero screens.
- Rust 1.100.1, Cargo 1.100.1, Apple Swift 6.4.2. Xcode Command Line Tools 27.2.0.0.1792721180. Full Xcode unavailable. Tart and Swiftly absent from PATH.
- Verified the local SSH host key, test UID and foreground console. Checked for competing managers and zero visible layer-zero windows. No manager ran in the everyday session. The harness used a temporary config and isolated socket and WAL. No app rebuild or signing after staging.
- Verified the copied daemon, CLI and watchdog SHA-256 hashes against the staged binaries. Daemon hash `bc7b5e445dd478864b867c64fec7d6f026ffc944251efaae8a6e42160fafb9c1`.

## Original build results

The first sandbox run lacked registry access and failed 15 tests in a separate offline copy. An independent Unix socket bind returned EPERM. The initial fixture aborted before observation. The following results supersede that run using the original unchanged Cargo.lock with normal network and socket access.

| Check | Result | Evidence |
|---|---|---|
| Native debug build, probe and bundle | PASS | arm64 daemon, CLI and watchdog. Valid plist. Signed watchdog, CLI and enclosing app in that order. Individual and outer strict verification passed. |
| Direct linkage | PASS | No direct HIToolbox or ScreenCaptureKit. Watchdog linked only libSystem and libiconv. Daemon imports RegisterEventHotKey. |
| Screen Recording and Input Monitoring prompts | NOT TESTED | No matching request symbols found in import audit. Runtime consent behavior remains unknown. |
| cargo xtask check | PASS | Format, both Clippy passes, dependency checks, built-in SAST, 267 default and 267 all-feature tests, doc test command. The two runs overlap. |
| cargo xtask security | PASS | Built-in checks, Semgrep (24 rules, 103 files, zero findings), Gitleaks and cargo-deny passed. Duplicate version warnings for syn, toml_datetime, toml_edit and winnow. cargo-audit and zizmor unavailable and skipped. |
| cargo machete | PASS | Initially missing. Installed in a temporary prefix alongside cargo-deny. No unused dependencies. |
| Rust oracle | PASS | 13 scenarios, three allowlist entries and upstream patch SHA-256 verified. |
| Swift differential comparison | BLOCKED | Pinned upstream a35cf1960637f0416ecd5375b28ba726a432bc2f available. Driver rejected CLT-only environment missing SwiftUIMacros. Local comparison did not run. |
| Swift differential comparison on macOS CI | PASS | [Exact main commit job](https://github.com/accolver/aerogrid/actions/runs/49471610655/job/152293095126) logged Swift 6.4.3, 13 scenarios matched and three allowlisted divergences verified. This covers the oracle corpus only. |
| Hosted WindowServer | PASS | Two non-minimized AppKit windows reported by the signed fixture. Rust found both IDs on layer zero, then observed withdrawal of the first with the control still visible and unchanged process identity. Layer-zero count returned to zero. |
| Accessibility gate | PASS | Two initial launches rejected missing trust with exit 2 and no recovery journal. No prompt requested by the harness. |
| Authorized startup and tiling | PASS | Both CLI native IDs matched the fixture PID and AppKit IDs. Left and right frames were (8,47,888,1023) and (904,47,888,1023) in a (0,39,1800,1040) work area. Inner gap exactly 8 points. Original one-point tolerance retained. |
| Workspace subscription | PASS | Initial focused-workspace-changed for 1, then previous 1 and current 2. |
| Corner parking | FAIL | WAL had two matching IDs, PID and restore frames. Both targets were (1799,1078). Nine uninterrupted trials ended at (1799,1047) for both windows. The first trial also saw a work-area change. All ten stopped before SIGKILL. |
| Strict watchdog scenario | BLOCKED | Parking prerequisite failed. No crash from the specified corner was attempted. |
| Separate crash diagnostic | PASS | 10/10 automatic restorations from the measured offset. No manual recovery, stranded fixtures, stale journals or remaining fixture, daemon or watchdog processes observed at final cleanup. No already-visible control was included. |
| Everyday native suite | FAIL | 13 of 14 groups passed in each of the final two runs. Strict parking failed in both. |
| Additional coverage | NOT TESTED | Native Spaces and fullscreen, physical shortcuts and repeats, keyboard maps, dialogs, rapid churn, multi-display hotplug, mixed DPI, hangs, lock, sleep, replacement and rapid-switch crashes. |

## Original build everyday functionality

The local suite on branch validation/macos-native at 5da67e5 used the same authorized daemon. Only the separate Swift fixture was rebuilt. Each group launched a fresh manager with private TOML, socket and WAL, then checked cleanup. The two complete runs produced the same outcome. The last included frame evidence and an explicit floating-window ID check. All 14 groups shut down cleanly. Run from an empty, disposable single-display Aqua session using the prerequisites in tests/e2e/macos/README.md.

```sh
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --daily
```

| Group | Result | Native observation or check |
|---|---|---|
| Layouts | PASS | Horizontal and vertical tiles and both accordion orientations |
| Navigation | PASS | Four directional focus changes checked against AppKit key status and CLI IDs, plus swap and move |
| Resize | PASS | Width and height increased by 64 points, neighbors adjusted and balance restored |
| Presentation | PASS | WM fullscreen and floating transitions, sibling expansion and return to tiling |
| Grid | PASS | Four windows, two processes, 2×2 grid, cross-column focus, flattening and reflow on process exit |
| Mixed columns | PASS | Left vertical accordion beside two right tiles, focus transfer and return to grid |
| Nested cells | PASS | Six windows across three processes. Top-left pair overlapped horizontally, focus changed, the other cells kept their frames and the pair returned to tiles |
| Configuration | PASS | CLI binding dispatch, modal entry and exit, empty binding, gap reload, invalid TOML rejection and previous layout retained |
| Workspaces | PASS | Three round trips via an empty workspace and persistent names |
| Transfer | PASS | Move with focus, return to source and move back, with CLI membership and sibling geometry |
| Minimize | PASS | CLI native minimize, sibling expansion, fixture-initiated AppKit restore |
| Close | PASS | Target disappeared from CLI and native visibility, survivor expanded |
| Graceful shutdown | PASS | SIGTERM restored both pre-switch frames and removed the WAL |
| Exact parking | FAIL | Both frames at (1799,1047) versus (1799,1078) in the journal |

The usability checks require hidden windows to lie along the horizontal edge with at most one point inside the work area. The separate strict check still enforces both coordinates. In the six-window test the overlapping windows occupied (8,47,856,510) and (40,47,856,510). After retiling they occupied (8,47,440,510) and (456,47,440,510). The four other windows retained their frames. Earlier harness iterations exposed invalid CLI filter combinations, a changing Dock work area and a focus assumption. The final checks use workspace-scoped PID filters, contemporaneous AppKit work areas and explicit focus history. The original one-point tolerance remains unchanged.

Local evidence is under target/native-evidence/daily, including the last two run logs, per-group observations and the observed and journaled positions. These runs used the original daemon and the test changes subsequently committed in `97d9503`.

## Original build recovery and performance

**Strict baseline 0/10 complete. Diagnostic recovery 10/10 successful.** The diagnostic required the original corner predicate to fail for both windows and the actual position to equal (1799,1047) exactly. It verified the two fixture IDs, PID, tiled frames, events, each WAL restore frame and target, watchdog child, fresh native observation and socket peer. Only then did it kill the verified daemon, require kernel status −9 and wait for a newer AppKit observation with both original frames exactly restored and the WAL absent. This measures recovery from an observed fault. It does not satisfy the specified corner prerequisite.

All durations below are milliseconds on the debug build. Launch includes fixture startup, switch includes CLI invocation, and recovery includes signal dispatch, PID verification and polling. AppKit samples every 100 ms. These are observed completion times, not internal dispatch timings.

| Trial | Launch to tiled | Switch to offset | Kill to verified restore |
|---:|---:|---:|---:|
| 1 | 316.73 | 116.81 | 221.17 |
| 2 | 316.44 | 120.10 | 224.09 |
| 3 | 312.38 | 124.73 | 228.35 |
| 4 | 314.91 | 116.40 | 229.92 |
| 5 | 314.25 | 118.29 | 231.99 |
| 6 | 308.31 | 120.23 | 227.01 |
| 7 | 316.57 | 119.57 | 233.18 |
| 8 | 313.83 | 118.50 | 222.42 |
| 9 | 316.87 | 115.84 | 222.98 |
| 10 | 307.26 | 116.53 | 221.06 |
| Median | 314.58 | 118.40 | 225.55 |

- CLI process launch through response for `list-windows --all --count` on an empty desktop measured 2.78 ms median and 3.98 ms nearest-rank p95 over 200 samples. The maximum was 9.64 ms. This is below the 5 ms p95 budget for this query. The specific TDD workspace-switch workload remains unverified.
- Empty desktop daemon CPU increased by 0.05 seconds over 12.036 seconds, approximately 0.42% of a core against a target below 0.1%. A short sample using `ps -o time=` starting just after startup warrants a longer release-build measurement. `vmmap -summary` reported physical footprint 12.7 MB, peak 12.8 MB, below the 40 MB target.
- No physical hotkey latency measurement against the 16 ms p95 budget. No conclusions about long-term memory growth.

## Live findings

**High — Accessibility attribution in SSH tests.** Even after granting trust to the staged bundle, the original L5 test failed with exit 2. The same signed daemon and read-only arguments launched directly over SSH failed, while LaunchServices opened the private socket and the CLI returned zero windows. Commit `79d879129795abea1fc8b944430856cd7e4684c9` changes only the harness and its documentation. The existing real adoption assertion went from failing to passing with the bundle launcher. The final revision adds cleanup and identity hardening. No daemon rebuild or signature changes. The repeat of cargo xtask check, security with cargo-deny, and cargo machete passed.

Independent design review required a real kernel exit status and private socket peer verification. Code review caught failure cleanup depending on live IPC and incomplete startup cleanup. The revised wrapper separates cleanup from peer verification, resolves executable paths and checks the unique command. Review found no remaining high or critical launcher issues. A very late launch after the last cleanup scan remains possible. A separate non-GUI signal check returned -9, which does not establish watchdog recovery.

**High — corner parking mismatch.** The first trial failed to demonstrate the required hide. The reported work area changed from y=39 to y=30 and the foreground account changed around this trial. The precise timing of that switch is unknown. The final frames alone cannot distinguish an AX clamp, a later system reposition or a daemon error. In macOS eui.rs, apply_corner_hide reports Hidden on successful position write without reading back the frame. Across nine more runs, every sampled console identity remained the test user. The stable 31-point vertical mismatch is reproducible without switching accounts. No evidence identifies the exact source of the constraint yet. The authorized daemon was kept unchanged and the one-point tolerance was preserved. The fixture and daemon closed, and the original journal was copied before teardown. The local evidence archive parking1.tar contains the observations, events and saved journal.

## Independent adversarial review

These static assessments concern the original 563f1e4 daemon. The parking change does not address these race scenarios. They still need independent reproduction.

1. **Critical — unhide can outrun recovery tracking.** In aero-daemon/src/coordinator.rs lines 449–451 and 494–500, dispatch precedes pruning by requested unhide handle. The macOS engine queues work asynchronously (engine.rs lines 1728–1735). A stalled worker could leave a parked window without a journal entry. Test a kill during return to the visible workspace, with a second already-visible window protected against overwrite.
2. **Critical — unchanged parked frame can count as restored.** Both reviewers flagged macOS eui.rs lines 284–299 and native/ax.rs lines 937–943. Applied and Clamped can carry a readback still at the corner. Recovery counts either as success. Verify a refused position write retains the WAL and prevents cleanup.
3. **High — incomplete recovery evidence.** Missing process identity and incomplete AX window enumeration can be mistaken for stale or closed windows (native/ax.rs lines 239–264, 861–868 and 914–916). Inspect partial startup recovery followed by journal replacement (daemon main.rs lines 2027–2040 and 2120–2144). Exercise boot lookup failure, corrupt WAL and TCC loss separately.
4. **High — stale discovery and focus.** A worker can finish a slow batch after process teardown, or return a focus result after frontmost PID changes (native/worker.rs lines 1102–1127, 1357–1430 and 1475–1490). Test handle reuse and cross-app focus during a hung AX read.
5. **Medium — delayed operations.** Review AXRaise failure masked by AXMain success (native/ax.rs lines 511–522), sequential attribute queries and watchdog timeout while the launched recovery process remains alive. AX thread affinity, notification loops, geometry echoes, classification and registration conflicts still need native stress evidence.

The standard desktop harness kills after stable parking and compares against pre-hide tiled frames. It does not cover in-flight unhide or an already-visible stale journal entry. Run those separately after the baseline. Stage once in the disposable account, authorize that exact app and preserve its signature through all trials.

## Commands and evidence

The original run and follow-up used separate build directories. The follow-up installed cargo-machete and cargo-deny under a temporary prefix and added its bin directory to PATH. The hosted test ran over SSH in the isolated account with the signed fixture copied into the staging root. The full test started only after the foreground and isolation checks.

```sh
WORK=$(mktemp -d)
sw_vers
uname -sm
system_profiler SPDisplaysDataType
rustc -V
cargo -V
xcodebuild -version
swift --version
git rev-parse HEAD
cargo xtask check
cargo xtask security
cargo install --locked --root "$D/tools" cargo-machete cargo-deny
PATH="$D/tools/bin:$PATH" cargo xtask security
PATH="$D/tools/bin:$PATH" cargo machete
cargo xtask bundle-macos
cargo xtask diff-oracle --rust-only
cargo xtask diff-oracle --upstream-dir /private/tmp/aerogrid-v030-verify/upstream-a35cf19
bash tests/e2e/macos/build_fixture.sh "$WORK"
cargo build --locked -p aero-backend-macos --example observe_fixture
python3 -B tests/e2e/macos/hosted.py "$WORK/AeroGridFixture.app/Contents/MacOS/AeroGridFixture" target/debug/examples/observe_fixture
AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh
cargo tree --locked -p aero-backend-macos -p aero-daemon -p aero-watchdog -p aero-cli -e normal,build --prefix none --format '{p}'
cargo test --locked -p aero-backend-macos -p aero-watchdog --all-features
cargo test --locked -p aero-daemon --test l4_adversarial --all-features
cargo test --workspace --doc --all-features
cargo test --workspace --all-targets --all-features --no-fail-fast
```

Bundle checks used `plutil -lint`, `file`, `codesign --verify --strict --verbose=2`, `otool -L` and `nm -u`. The temporary observer copied frames and WAL before harness cleanup during runs 2–10. The additional isolated diagnostic ran as `python3 -B clamp_recovery.py` ten times. The local archive validation-evidence.tar includes the diagnostic and observer scripts, timing data, before/offset/after frames and journal copies. Raw host logs are excluded from the PR. Current evidence includes hosted.log, first.log, retry.log, audit.log, xtask check.log, security-local.log and machete-local.log. Host paths are omitted.
