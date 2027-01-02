# Linux native validation

Release status: **blocked**. See [Linux release gates](LINUX_TODO.md).
All local desktops below are disposable. Never use these commands to replace
an active user's WM. No physical display or session settings were changed.

## Local Linux checks (2027-01-01)

Candidate `a104b1a` (x86-64 Linux, Rust 1.101.0). These are local results, not a release sign-off. Use a private runtime directory and Xvfb on PATH. Do not run desktop recovery tests against a working login.

- `cargo test --locked --workspace --all-targets` passed 936 tests with one ignored blocked-reload helper. Repeating with `--all-features` produced the same counts. All-feature doctests, `cargo fmt --all -- --check` and strict workspace Clippy (`--all-targets -- -D warnings`, with and without `--all-features`) passed.
- `cargo xtask verify-deps`, `cargo xtask diff-oracle --rust-only`, `cargo machete` and built-in `cargo xtask security` passed. cargo-deny, cargo-audit, Opengrep/Semgrep, Gitleaks and Zizmor were unavailable locally. The four release binaries built with `--locked`. `readelf -d` found no forbidden daemon libraries.
- `bash tests/e2e/linux-wayland/run-headless-wayland-e2e.sh` passed, including 19 private D-Bus tests. ESLint, shexli and qmllint were unavailable. `python3 -B tests/e2e/test_gnome_failure.py` passed 14 tests.
- [X11 loaded run](tests/e2e/linux-x11/LOADED.md), 50 windows: idle-host CLI p95 was 0.985/1.002 ms for workspaces 2/1. Instrumented p95 was 0.554/0.564 ms. Worst Brain/WAL p99 was 71.033/58.269 µs. Both runs restored all windows. Earlier runs during compilation exceeded 5 ms (12.534–23.543 ms). Schedule timing separately from builds. These results do not establish Wayland or physical hotkey latency.

### Isolated package and desktop checks at `a104b1a`

- Rootless Podman built the Debian, Fedora and Arch packages from `git archive` using the pinned tool images in `tests/e2e/linux-package/Containerfile` (Fedora registry qualified, digest unchanged). After vendoring, `tests/e2e/linux-package/build.sh` ran offline. All three packages passed 13 payload checks each and SHA-256 verification. These are unsigned development artifacts, not upgrade or login tests.

- GNOME 48.8 passed immediate (20/20) and delayed (21/21) WAL collision scenarios including SIGKILL restoration. The hosted failure lost the error cause when formatting the menu label. The native trace showed both windows re-hidden. Recovery deadlines did not change.
- KWin passed 103 checks across six runs. KWin 6.8.4 passed GTK lifecycle, replacement crash recovery, priority reversal and occupied-output recovery at equal and mixed scales. KWin 6.6.4 / Qt 6.10.2 passed 35 PyQt6 checks. Stale-session unit tests passed without changing recovery behavior.
- Firefox 151 and Chromium 148 passed X11 tab merging, remapping and recovery. VSCodium 1.143.17232 opened a new editor and restored windows with 512 MiB shared memory. During development, both 63 MiB controls timed out after remapping. See [X11 fixture setup](tests/e2e/linux-x11/browser.md).

Still required: [release gates](LINUX_TODO.md), including 24-hour endurance per backend, physical input, monitor removal, login/lock/wake and package lifecycle tests. Use [manual sessions B–D](MANUAL_VALIDATION.md) in disposable accounts.

## Linux recovery and performance evidence (2026-12-20)

These revisions are separate candidates. No single build has passed every
release gate.

### Wayland version matrix ([#31](https://github.com/accolver/aerogrid/issues/31))

Hosted headless sessions on the `35586c9` source tree verified two native
clients tiled with 8 px gaps, bridge replacement and restoration of both
original frames after SIGKILL. Counts are completed crash scenarios in the
linked jobs. They do not establish physical session support.

| Compositor | SIGKILL recoveries | Evidence and exceptions |
|---|---:|---|
| GNOME Shell 46.0 | 3 | [Rerun](https://github.com/accolver/aerogrid/actions/runs/50603847680/job/156147424437) after [WAL deadlines on reload](https://github.com/accolver/aerogrid/actions/runs/50603847680/job/156144612730), tracked in #92 |
| GNOME Shell 48.7 | 3 | [Lifecycle and fast reconnect](https://github.com/accolver/aerogrid/actions/runs/50603847680/job/156147426127) |
| GNOME Shell 51.0 | 1 | [Lifecycle and gestures](https://github.com/accolver/aerogrid/actions/runs/50603847685/job/156144612316) |
| KWin 6.3.6 | 3 | [Six unload restorations](https://github.com/accolver/aerogrid/actions/runs/50603847680/job/156147425827); separate timeout on `f08a857` tracked in #212 |
| KWin 6.6.7 | 2 | [New windows](https://github.com/accolver/aerogrid/actions/runs/50603847651/job/156144612596) and [pre-existing clients](https://github.com/accolver/aerogrid/actions/runs/50603847651/job/156144612259), two unload restorations each |

### GNOME modal replacement (#30)

At `1f4946c`, [Shell 46](https://github.com/accolver/aerogrid/actions/runs/50613784596/job/156175848079)
and [Shell 48](https://github.com/accolver/aerogrid/actions/runs/50613784596/job/156175847914)
passed with the observer enabled before the bridge. Alt+S entered a modal
mode. Disabling the bridge released the grab while the daemon retained
the mode. The replacement acquired a fresh grab, bare H changed modes,
and Escape restored a working Alt+S. A separate Shell 46 job missed the
[sixth gesture](https://github.com/accolver/aerogrid/issues/42#issuecomment-7885178901)
before modal testing; its [unchanged retry](https://github.com/accolver/aerogrid/actions/runs/50613781356/job/156178421843)
passed both fixtures. These runs kept the compositor and daemon alive.

### Merged Wayland checks

`35586c9` has the same tree as `d7a59ba` from [#103](https://github.com/accolver/aerogrid/pull/103).
[Shell 46](https://github.com/accolver/aerogrid/actions/runs/50603847680/job/156147424437)
re-hid both windows after an injected WAL collision without a CLI probe.
[Shell 48](https://github.com/accolver/aerogrid/actions/runs/50603847680/job/156147426127)
restored owned windows and pruned the journal after fast reconnect.
[Transport and daemon tests](https://github.com/accolver/aerogrid/actions/runs/50603847635/job/156147273738)
covered delayed hide receipts, legacy probe pressure, silent configure
expiry, authenticated replacement and stale modal replies. The first Shell 46
attempt recorded deadlines for WAL 4 and 5 with both tiles still visible.
The source of that delay remains open in [#92](https://github.com/accolver/aerogrid/issues/92).

In a separate instrumented run at `b8d5091`, both [Shell 46 PR](https://github.com/accolver/aerogrid/actions/runs/50614516504/job/156178170031)
and [push](https://github.com/accolver/aerogrid/actions/runs/50614502598/job/156178122766)
jobs recorded the injected WAL 4 write failure before rename, with no hide
dispatch. WAL 5 acknowledgment/dispatch offsets were 278/329 µs and
606/658 µs respectively. Both verified native re-hide before querying
timings. Neither reproduced the double deadline.

On Shell 48 at `5c38fa9`, [same-stream refresh](https://github.com/accolver/aerogrid/issues/230)
left both tiles visible after WAL 9 and 10 timed out. Shell received
the warnings 2.476 ms apart; the archive lacks daemon timestamps. With
relative submission times and fresh frame and journal checks at `f7fec65`,
both [PR](https://github.com/accolver/aerogrid/actions/runs/50618263159/job/156189859729)
and [push](https://github.com/accolver/aerogrid/actions/runs/50618243901/job/156189799748)
runs passed re-hide, disable and recovery. The original delay remains unexplained.

On `323389c` (same tree as `b2a1ac9`), [KWin delivery tests](https://github.com/accolver/aerogrid/actions/runs/50600327404/job/156133667124)
verified stale epoch rejection, ACK limits, lost reply deduplication and
gesture cancellation on a fresh snapshot. [Native KWin](https://github.com/accolver/aerogrid/actions/runs/50600327421/job/156133566788)
passed repeated unload and crash recovery. A later [unload timeout](https://github.com/accolver/aerogrid/issues/212)
on `f08a857` ended with no observer samples after tick 22.

### GNOME Qt adoption

On [hosted Shell 48.7 at `0babc9f`](https://github.com/accolver/aerogrid/issues/274),
both windows were logical `h_tiles` but still overlapped after 15 seconds.
The first frame was `[460,48,628,752]` instead of `[8,40,628,752]`.
Merged [#280](https://github.com/accolver/aerogrid/pull/280) added diagnostics.
At `e8441ce` the [injected displacement](https://github.com/accolver/aerogrid/issues/274#issuecomment-7891644234)
captured the 444 px overlap and a retry through sample 152. It did not
establish the hosted event order. [Ten fresh uninjected sessions](https://github.com/accolver/aerogrid/issues/274#issuecomment-7891997241)
passed through SIGKILL recovery at the original deadline. #274 remains open.

### Plasma mixed-scale display priority

On `35586c9`, KWin 6.3.6 changed output priority while AeroGrid kept the
[old primary for five seconds](https://github.com/accolver/aerogrid/issues/28#issuecomment-7886632890).
At `e3369e1`, both [PR](https://github.com/accolver/aerogrid/actions/runs/50626816580/job/156216499609)
and [push](https://github.com/accolver/aerogrid/actions/runs/50626796214/job/156216437059)
KDE jobs verified reversed startup and 2× → 1× → 2× priority changes.
KScreen, KWin and AeroGrid agreed twice per state. Monitor IDs, GTK
identities, frames and focus stayed stable. No output was disconnected.

The [occupied-output probe](https://github.com/accolver/aerogrid/issues/242)
failed before disconnect in two runs on `e3369e1`. The CLI assigned the
unfocused tile to monitor 2, but KWin reported `(644,8,628,784)` on monitor 1
for all 70 samples in each run. It overlapped the expanded control. A separate
[command regression](https://github.com/accolver/aerogrid/issues/242#issuecomment-7887426412)
produced both expected frames, including `(1288,8,624,384)` for the moved tile.

[Native traces](https://github.com/accolver/aerogrid/issues/242#issuecomment-7887705388)
showed GTK acknowledged the resize but waited for a frame callback. A
destination repaint released it; a source repaint did not. At
[`bd3a7ea`](https://github.com/accolver/aerogrid/pull/257), KWin first moved
the tile at its existing size, centered on the destination, then applied the
final frame. Both directions passed at equal and mixed scales. Disabling the
occupied 2× virtual output hid and journaled only the displaced tile. After
SIGKILL both windows were reachable before and after re-enable, with the
control frame unchanged. The workaround requires an unambiguous destination
and a rounded width or height change greater than 18 logical pixels.

Both [hosted KDE runs](https://github.com/accolver/aerogrid/issues/28#issuecomment-7888648937)
at `18a8dce` verified the round trips and disconnected recovery. At or below
18 logical pixels, the [drawing GTK probe](https://github.com/accolver/aerogrid/issues/258#issuecomment-7889597059)
at `d5545c5` stalled twice each at +2 and +18 px and once in two trials at +1 px. The
client acknowledged both resize offers without committing the new size.
Same-size and 19 px moves passed in both directions. A separate
[gap test](https://github.com/accolver/aerogrid/issues/263#issuecomment-7889864351)
found both windows stayed 1264 px wide after a priority change when only
the primary should have that width and the secondary should be 647 px wide.

Merged [#273](https://github.com/accolver/aerogrid/pull/273) resolved gaps per
workspace monitor. [#263 at `834845f`](https://github.com/accolver/aerogrid/issues/263#issuecomment-7890407323)
verified widths `(1264,647)` → `(647,1264)` over 30 fresh observations per
priority state on KWin 6.3.6.

The separate [#276 test harness](https://github.com/accolver/aerogrid/pull/276)
merged with [#258 still open](https://github.com/accolver/aerogrid/issues/258#issuecomment-7891010031).
At `fa3169c`, 19/20 cases passed. Drawing GTK outbound +18 px timed out:
the client acknowledged serials 34 and 35 but committed neither resize.
The frame remained `[644,8,628,784]` instead of `[1288,8,646,784]`.

### Plasma shortcut service

On [KWin 6.3.6 at `88f2f47`](https://github.com/accolver/aerogrid/pull/246),
the private compositor registered Ctrl+Alt+Shift+9. KGlobalAccel's
`invokeShortcut` switched workspaces before and after script replacement.
The test checked subscriber events, frames, focus, visibility and both
journal entries. This opt-in local run bypasses physical key recognition.

### Loaded X11 controls

At [`3be17a4`](https://github.com/accolver/aerogrid/pull/210) the baseline
and paired diagnostic each verified 800 transitions and restored 50 windows.
Workspace 2/1 CLI p95 was 1.630/1.660 ms and 1.694/1.703 ms respectively.
All 300 concurrent control intervals overlapped. Neither run reproduced
the [earlier slowdown](https://github.com/accolver/aerogrid/issues/70).

### Loaded workspace and journal timing

The first local #32 campaign used `c75d355` with the same `fc6d4a1`
release binaries for baseline and instrumented runs. Linux 6.18.64-Unraid,
tmpfs journals, two concurrent endurance campaigns, 50 windows in 15 processes.
Each value is the worst directional p99 in microseconds; populations were
scored separately. No individual sample exceeded either limit.

| Backend and input | Samples per direction | Synchronous workspace (limit 500 µs) | Stage B write (limit 200 µs) |
|---|---:|---:|---:|
| [X11 CLI](https://github.com/accolver/aerogrid/issues/32#issuecomment-7887016614) | 200 | 85.428 | 77.870 |
| X11 XTEST | 200 | 82.108 | 70.970 |
| [GNOME 48.7 CLI](https://github.com/accolver/aerogrid/issues/32#issuecomment-7887068055) | 100 | 70.121 | 82.616 |
| [KWin 6.3.6 CLI](https://github.com/accolver/aerogrid/issues/32#issuecomment-7887118968) | 100 | 64.963 | 78.979 |

X11 hid 25 windows each way. Wayland hid 50 on the outbound switch and
restored them on return, so only outbound writes were scored. Each Wayland
run excluded two verified warmup pairs. The write interval includes lock
wait and publication, not worker scheduling, durable storage or subsequent
pruning. These results do not measure hotkey-to-dispatch latency.

After the reporting and supersession fixes, all six matched release runs
at `6f715cf` passed under the same storage and workload conditions. The
instrumented runs verified 1,200 scored switches and 1,000 Stage B writes.
Worst directional p99 (workspace / write) was 91.423 / 79.331 µs on
[X11](https://github.com/accolver/aerogrid/pull/243#issuecomment-7887264029),
75.335 / 81.784 µs on [GNOME](https://github.com/accolver/aerogrid/pull/243#issuecomment-7887374371)
and 61.908 / 91.615 µs on [KWin](https://github.com/accolver/aerogrid/pull/243#issuecomment-7887318571).
All six idle intervals recorded zero ticks over 60 seconds.

[Hosted Ubuntu Xvfb at the same revision](https://github.com/accolver/aerogrid/issues/200#issuecomment-7887349740)
failed the pager and focus-left cases. Six writes reached `rename` within
199 µs of submission but spent 80.682–111.508 ms between the timestamps
around that call. Each exceeded its authorization deadline. No hide was
dispatched. The timestamps include time the writer may have been off CPU.
Two [scheduler diagnostic runs](https://github.com/accolver/aerogrid/issues/200#issuecomment-7887839389)
on `660e719` passed 294/294 Xvfb cases without reproducing those stalls.

### KWin receipt and prune checks

On merged `020ad1c`, [#177](https://github.com/accolver/aerogrid/issues/177#issuecomment-7893022696)
passed 20/20 configure tests plus restoration, stale re-hide and failed-prune
checks. Private KWin 6.3.6 preserved frames, identities, flags and focus for
50 GTK windows across 102 hide/show pairs **per** workload. CLI p95 hide/show
was 0.838/0.808 ms (`loaded`) and 0.747/0.794 ms (`loaded-live`).
[Independent journal captures for #207](https://github.com/accolver/aerogrid/issues/207#issuecomment-7893019332)
verified +50 generations per show (first 2→52, last 5153→5203) and +1 per
subsequent hide. These runs did not measure hotkey latency.

### X11 hotkey dispatch

At [`8326c0e`](https://github.com/accolver/aerogrid/pull/255), each loaded
release run verified 800 workspace changes and restored all 50 windows.
For 200 XTEST events per direction, the time from resolved keypress to
first show dispatch return was 138 µs p95 to workspace 2 and 140 µs to
workspace 1. Final hide dispatch included the 16 ms arrival barrier and
took 17.972/17.899 ms p95 respectively. All 400 first dispatches were under
16 ms; all 400 final hides exceeded it. These timings exclude physical
keyboard delivery and do not establish when the worker applied each change.

The [first uninstrumented CLI run](https://github.com/accolver/aerogrid/issues/70#issuecomment-7888045289)
missed the 5 ms p95 budget at 5.283 ms to workspace 2. The repeat measured
1.765/1.855 ms to workspaces 2/1. The variance remains unexplained.

### Wayland endurance

The [release fixture at `f07b161`](https://github.com/accolver/aerogrid/pull/204)
passed 326 switches each on GNOME 48.7 (65.290 s) and KWin 6.3.6
(65.196 s). Each final hide reached journal sequence 165. After SIGKILL,
both originals returned without disturbing the focused control. All 30
hosted checks passed. The short runs do not establish long-term stability.

The [24-hour GNOME attempt](https://github.com/accolver/aerogrid/issues/249)
failed after about five hours, before the crash phase. The last periodic
checkpoint recorded 89,078 switches at 17,976.76 seconds. During the failed
switch to workspace 2, the observer advanced 50 ticks but both tiles
were still visible and journal 44,613 was still empty. The [failure
recorder](https://github.com/accolver/aerogrid/issues/250) raised `TypeError`
after saving the native, journal and checkpoint snapshots.

The [GNOME recorder fix](https://github.com/accolver/aerogrid/pull/254) and
[KWin counterpart](https://github.com/accolver/aerogrid/pull/256) preserved
the original timeout and evidence for 2, 50 and 50 windows in private soak,
loaded and loaded-live failure controls on each compositor. A separate
[GNOME diagnostic run](https://github.com/accolver/aerogrid/issues/249#issuecomment-7888071776)
verified 326 switches and crash recovery in 65 seconds. Its injected failure
occurred after publication, unlike the unchanged journal in the long run.

The [KWin 6.3.6 attempt at `c037773`](https://github.com/accolver/aerogrid/issues/33#issuecomment-7896643408)
failed after about 9.6 hours, before SIGKILL. The last periodic checkpoint
recorded 172,320 switches at 34,537.697 seconds. The [#290 reconstruction](https://github.com/accolver/aerogrid/issues/290#issuecomment-7896678948)
found 75 more complete hide/show pairs in a contiguous native trace,
implying 172,470 completed switches. Attempt 172,471 failed: both tiles
remained visible in all 50 fresh samples observed during the five-second
deadline. The sample count was not a separate limit. Unlike GNOME, the
journal advanced from 258708 to 258710 with two `WaylandMinimize` entries.
This proves neither retry nor dispatch. The older recorder raised `TypeError`.

On merged `020ad1c`, [#252](https://github.com/accolver/aerogrid/issues/252#issuecomment-7893022738)
verified that forced KWin soak, loaded-live and loaded timeouts preserved
the original exceptions and bounded, title-free evidence for 2/50/50 windows.
The 30-switch control restored both originals after SIGKILL with focus
preserved. Neither Wayland backend has completed the 24-hour gate.

### Recovery during a pending show

[#35 passed on merged `afea27b`](https://github.com/accolver/aerogrid/issues/35#issuecomment-7892352811)
with locked release builds. Repeat these checks on the final release candidate:

- [X11/Xvfb 643/643](https://github.com/accolver/aerogrid/issues/35#issuecomment-7891977588):
  100 trials each for interrupted adoption, shutdown and topology refresh,
  marker write/readback refusal and watchdog redirect refusal/recovery,
  plus 43 other cases.
- [GNOME 48.7 7/7](https://github.com/accolver/aerogrid/issues/35#issuecomment-7891488333):
  two trials each for withheld show, interrupted prune and replacement,
  plus ordinary lifecycle.
- [KWin 6.3.6 9/9](https://github.com/accolver/aerogrid/issues/35#issuecomment-7892350377):
  six interruptions plus lifecycle and two occupied-output controls.
  Partial proof retired only the confirmed entry. Missing proof or a blocked
  rename retained both entries at sequence 2. On both compositors each
  interrupted trial restored once without disturbing the visible control.

Earlier failures and individual regression trials:

- **GNOME Shell 48.7:** [#187 at `869782c`](https://github.com/accolver/aerogrid/issues/35#issuecomment-7881967973)
  passed five release trials. The bridge received the show but had not
  dispatched it when the daemon died. Journal sequence 2 retained the sole
  record. The disconnect timer restored exactly one target after
  3,000,125–3,000,175 µs without changing the visible control. The test
  rejected a 1,200 ms timer. Before #116, the same journal assertion failed
  on Shell 46 and 48. The [hosted Shell 46 run](https://github.com/accolver/aerogrid/actions/runs/50591779952/job/156107080957)
  passed with 3,000,324 µs grace, one restoration and no control mutations.
- **GNOME after native show:** At `3a60965`, the native show preceded the
  journal rename by 247 µs on local Shell 48.7 and by 301/262 µs on
  [Shell 46 PR](https://github.com/accolver/aerogrid/actions/runs/50620626668/job/156197222817)
  and [push](https://github.com/accolver/aerogrid/actions/runs/50620608541/job/156197166830).
  Killing the daemon at rename entry preserved both the published sequence 2
  and empty unpublished candidate 4 byte-for-byte. The target was restored
  exactly once. Neither frame changed during the three-second disconnect
  grace period. Both hosted runs also passed the withheld-show test.
- **KWin 6.3.6:** [#177 at `08cfea7`](https://github.com/accolver/aerogrid/issues/177#issuecomment-7881760024)
  failed. Before rename, sequence 2 still had one entry but the pending
  sequence 3 was empty. After rename, a new inode held zero entries while
  KWin still owned the minimized target. The timer later restored the target
  with the original flags and no visible-control changes. This confirms
  premature journal removal even though recovery succeeded. With the
  [receipt fix at `07cc18f`](https://github.com/accolver/aerogrid/issues/177#issuecomment-7882463247),
  both crash probes retained the original inode and sole entry. The 50-window
  run measured 1.44/1.47 ms CLI p95 for hide/show. The newer base `2bd50b5`
  reproduced both failures before the fix was ported. At [the published
  port `695f3d3`](https://github.com/accolver/aerogrid/issues/177#issuecomment-7884014551)
  both release probes retained sequence 2, the inode and the sole entry.
  The timer restored one window and the visible control never changed.
- **GNOME extension replacement:** [Three private Shell 48.7 trials](https://github.com/accolver/aerogrid/issues/35#issuecomment-7888445984)
  at `b69a32c` killed the daemon with one replacement hide receipt withheld.
  The stream advanced from 1 to 2, hide generation from 14 to 15 and journal
  sequence from 2 to 4. Each trial restored exactly one window after at least
  three seconds, preserving the sibling, frames, flags and journal bytes.
  In a [separate hosted GTK test](https://github.com/accolver/aerogrid/issues/260),
  reload and workspace return passed but the final hide timed out. Journal
  sequences 37 and 38 both drew timeout warnings. Delaying the two final
  renames reproduced the symptom locally. [Ten hosted repeats](https://github.com/accolver/aerogrid/actions/runs/50642242155/job/156264820337)
  at `46e164a` passed through crash recovery. The original writer timing is unknown.
- **KWin partial recovery:** [Private KWin 6.3.6 at `69a9caa`](https://github.com/accolver/aerogrid/pull/248)
  showed one of two hidden windows. With the matching restoration receipt,
  the new journal retained only the hidden sibling. Withholding that receipt
  while preserving geometry feedback left the two-entry journal byte-identical.
  In both cases, killing the daemon restored exactly one window and left the
  visible control unchanged.
  [At `37ecd84`](https://github.com/accolver/aerogrid/issues/35#issuecomment-7887839358),
  SIGKILL before rename preserved the published two-entry journal (sequence 2)
  and the separate one-entry candidate (sequence 3).
- **KWin script replacement:** [At `5525fe4`](https://github.com/accolver/aerogrid/pull/251),
  the replacement script re-hid the target at generation 18 after generation
  17. The journal advanced from 2 to 4. Killing the daemon before the hide
  acknowledgment restored the target once with no visible-control changes.
- **X11:** [Ubuntu on `f266fab`](https://github.com/accolver/aerogrid/actions/runs/50589350783/job/156099618466)
  failed two of 27 Xvfb cases on a branch without #79. Churn turn 4 and
  fullscreen collision both left the intended hidden client visible.
  Sequences 17 and 11 each contained the matching lifetime-marked entry,
  unlike the earlier empty-journal reports. The [unchanged retry](https://github.com/accolver/aerogrid/actions/runs/50589350783/job/156106874719)
  passed without identifying the cause. On merged `66e5a0b`, [100 release
  Xvfb runs](https://github.com/accolver/aerogrid/issues/48#issuecomment-7883040215)
  each ran churn with watchdog recovery, fullscreen lifecycle and first-write
  collision concurrently. All 300 cases passed without retries.
  At `221910d`, [two Ubuntu attempts](https://github.com/accolver/aerogrid/issues/200#issuecomment-7885612927)
  recorded churn deadlines with matching marked records. The standalone
  instrumented Xvfb suites at `51f6ac7` passed 245/245 with [default features](https://github.com/accolver/aerogrid/actions/runs/50618459454/job/156190467137)
  and 245/245 with [all features](https://github.com/accolver/aerogrid/actions/runs/50618782006/job/156191438565).
  The standalone runs omit the preceding workspace CI workload.

### X11 application fixtures

On `35586c9`, [Chrome 158](https://github.com/accolver/aerogrid/actions/runs/50606605901/job/156153235717)
and [sandboxed Debian Chromium](https://github.com/accolver/aerogrid/actions/runs/50606605941/job/156153235783)
passed cold adoption and both single- and multi-tab merges on the first
attempt. All four merge scenarios verified document identity, the original
pair after close, move and remap of B, and watchdog restoration.

[Chrome at `6cbd2c2`](https://github.com/accolver/aerogrid/actions/runs/50614331237/job/156177567165)
reproduced [#96](https://github.com/accolver/aerogrid/issues/96) when dragging
back immediately after detachment. At 82 ms the button was down. A direction
8 `_NET_WM_MOVERESIZE` request preceded a tile swap; the source retained
the document and focus. The single- and multi-tab controls with a spare-tab
preflight merged successfully. The trace does not reveal Chrome's hit test.

On [Chrome 158 at `69b7e2a`](https://github.com/accolver/aerogrid/actions/runs/50618299524/job/156189976247),
both 83 ms presses produced direction 8 and a swap, even when the first
motion leg finished at 408 ms instead of 186 ms. A 324 ms press completing
the same leg at 406 ms merged. With quarter-duration browser animations,
an 84 ms press completing at 182 ms also merged. This supports sensitivity
to browser animation at press time. The two default early cases still fail.

The [independent Chrome 158 run at `327db48`](https://github.com/accolver/aerogrid/actions/runs/50622423129/job/156202834456)
used a private Xvfb display without AeroGrid or a move handler. The caption
control requested a native move and the late press transferred the document.
Direct (86 ms) and early-held (84 ms) presses both emitted direction 8 at
(1422, 21) and left the document on the source. At quarter animation duration
the 85 ms press transferred it. Chrome can therefore request a window move
without AeroGrid. This does not verify a managed merge or watchdog recovery.

At `4bc000a`, the [managed Chrome caption test](https://github.com/accolver/aerogrid/actions/runs/50624681679/job/156209877432)
observed the source tracking the pointer, then an exact A/B/source → source/B/A
swap with the source focused. Closing it restored A/B. Single, multi, late
and shortened-animation transfers passed. The [native Xvfb test at `bd650fb`](https://github.com/accolver/aerogrid/actions/runs/50624108040/job/156208091551)
verified the same direction-8 request with Button1 held and rejected it after
release in both feature configurations.

The [strict immediate run](https://github.com/accolver/aerogrid/actions/runs/50624686661/job/156209899334)
failed twice. Early-held requested a move instead of merging. Direct stopped
before detachment: the first title persisted after the second-tab click
([#238](https://github.com/accolver/aerogrid/issues/238)). Only the former
provides drag-back evidence.

At `fb4db68`, the [cold click failed without AeroGrid](https://github.com/accolver/aerogrid/actions/runs/50628670619/job/156222717745).
The pointer reached the expected child and released at 40 ms, but the first
title persisted for 12 seconds. Caption and late-transfer controls passed.
Both [managed immediate gestures](https://github.com/accolver/aerogrid/actions/runs/50628671194/job/156222258999)
selected the tab, then requested native movement instead of merging.

At `e554b42`, [two cold runs without AeroGrid](https://github.com/accolver/aerogrid/issues/238#issuecomment-7888851985)
hid the new document at 308 ms on its own clock. Only the successful
selection recorded animation callbacks before then (159 and 171 ms).
Those callbacks do not identify the tab under the pointer. After successful
selection, [both managed gestures](https://github.com/accolver/aerogrid/issues/96#issuecomment-7888831126)
requested native movement and failed the strict transfer check.

[Debian Chromium at `f351ba8`](https://github.com/accolver/aerogrid/actions/runs/50627162555/job/156217569989)
transferred the document and remapped B, then timed out returning to A.
[Both cases passed at `fb4db68`](https://github.com/accolver/aerogrid/actions/runs/50628667363/job/156222241389)
with the same browser fixture. `9e2b719` adds failure snapshots for that
return direction; the original timeout remains unexplained.

All eight `browser_properties.py` checks passed on `66e5a0b` with
`-Walways::ResourceWarning` and no resource warnings. They cover shrinking
titles, startup timeouts, cleanup, renderer identification and failure snapshots.
The [sandboxed VSCodium run](https://github.com/accolver/aerogrid/actions/runs/50598893423/job/156129098910)
on `78c0696` passed both remaps and the journal identity check. The watchdog
restored both 1920×1080 frames. The [independent PR job](https://github.com/accolver/aerogrid/actions/runs/50598868849/job/156129021544)
passed the same checks. Neither run reproduced the original #185 timeout.
The [failure recurred at `660e719`](https://github.com/accolver/aerogrid/actions/runs/50632140484/job/156233134442)
on remap B. [#253](https://github.com/accolver/aerogrid/pull/253) adds
pre-cleanup diagnostics for subsequent failures.

### Debian package lifecycle

[Full local packages](https://github.com/accolver/aerogrid/issues/34#issuecomment-7884841132)
passed `66e5a0b` → `35586c9` → rollback → remove → purge and a separate
fresh install and direct purge in disposable Debian 13 roots. The final
[#225 harness](https://github.com/accolver/aerogrid/pull/225) also reinstalled
from `config-files` after removal. [Six installed X11 starts](https://github.com/accolver/aerogrid/issues/34#issuecomment-7884942591)
across three profiles verified dotfile discovery, reload, `cmd-h = []` and
mode switching. Skipping the helper state update on upgrade failed the
check as expected. Package operations preserved user TOML and bridge files.
Run `install-bridge` again after upgrade or rollback to refresh user copies.
This first run used seeded dependency records.

A [separate Debian 13.8 apt run](https://github.com/accolver/aerogrid/issues/34#issuecomment-7885293828)
used the original guest package database and byte-identical rebuilds.
With required dependencies already installed, apt 3.0.4 completed install,
upgrade, downgrade, removal and purge using `--no-install-recommends`.
All 11 payload checksums matched after each install. Apt rejected a missing
dependency without changing dpkg state. Selection from an empty database
was simulated using signed trixie metadata.

In a [networkless Debian 13.8 QEMU guest](https://github.com/accolver/aerogrid/issues/34#issuecomment-7885540922),
apt installed all 103 packages with recommendations enabled, including
WirePlumber and PipeWire. After install, upgrade and downgrade, the user
manager reported AeroGrid disabled and inactive with zero starts and
restarts. Removal left `config-files`; purge cleared the unit, package
record, binaries, bridges and helper state. `apt-get check` and `dpkg --audit`
passed. The guest did not test graphical login or audio functionality.

The [packaged Wayland matrix](https://github.com/accolver/aerogrid/issues/34#issuecomment-7885616052)
passed 12/12 private sessions: GNOME 48.7 and KWin 6.3.6, each with GTK
and Qt 6.8.2, across `66e5a0b` → `35586c9` → `66e5a0b`. Each sequence
reused its private user data directory. All eight transitions retained the
old bridge until the packaged CLI refreshed it. The refreshed files matched
the package before and after each run. All runs verified focus transfer,
re-hide and restoration of both original frames after SIGKILL. These
extracted packages ran in fresh compositor sessions, not during a live
desktop upgrade.

In [12 further stages with the compositor kept alive](https://github.com/accolver/aerogrid/issues/34#issuecomment-7885722848),
the same clients retained their native IDs and passed focus, hide and
graceful restoration checks. Those checks did **not** prove a code change.
GNOME retained the original extension object and KWin still mapped the
original compiled QML after disable, refresh and re-enable in both directions.
Fresh compositor controls with the same user data and caches loaded the
requested versions. Save work and start a new Wayland session after refresh.

### Debian service opt-in

The [Debian package at `66e5a0b`](https://github.com/accolver/aerogrid/issues/82)
was built with `dpkg-buildpackage -d -us -uc -b` and debhelper 13.24.2
(compat 13). Package SHA-256:
`c39d02bdd4500d2b3b8bf9186bf0b47498ac1c5dc8dd3499752305247af34fb2`.
The pre-fix control enabled the service globally. Eight disposable-root
cases passed: fresh install, untouched upgrade, and enabled and disabled
upgrades for legacy, per-user and global configurations. Prior packages
were unit-only fixtures with generated maintainer scripts.

In a networkless QEMU guest with Linux 6.12.117, systemd 257.13, private
D-Bus and Xvfb, the fresh install was disabled globally and per user and
had never started. Explicit `enable --now` started the packaged daemon;
the CLI returned `main` with zero service restarts. `disable --now` left
the unit inactive and disabled. Physical login remains a separate check.

### Restore confirmation and ownership

[KWin `ef65b04`](https://github.com/accolver/aerogrid/pull/170#issuecomment-7881568191)
preserved both crash records after restarting without a bridge and shutting
down with zero managed windows. Both hosted KWin 6.6 adoption paths passed.
[KWin `615e04c`](https://github.com/accolver/aerogrid/pull/174#issuecomment-7881604903)
passed 32 QML cases, both native 6.3.6 recovery paths and all 27 hosted
checks after unchanged registry retries.

[GNOME `96841fb`](https://github.com/accolver/aerogrid/pull/186) combines
the timeout handling in #182 with native refusal reporting. Shell 48.7
retained the journal through partial shutdown and failed D-Bus recovery in
three trials. A successful retry restored the remaining window. GTK and Qt
crash recovery, 19 bridge tests and 12 Rust 1.85 transport/shutdown tests
passed. Both this branch and [bounded D-Bus fallback `8351153`](https://github.com/accolver/aerogrid/pull/190)
passed all 23 hosted checks each. Client cancellation cannot retract an
already delivered recovery request.

[Shutdown barrier `8a9d004`](https://github.com/accolver/aerogrid/pull/194)
passed ten journal tests, including a late rename after a timed-out hide.
An empty KWin reply previously removed that late publication. Removal now
requires the same daemon PID, sequence and entries. The disk check alone
did not establish [per-window release under #177](#kwin-receipt-and-prune-checks).
[Tray and runtime `c5a1872`](https://github.com/accolver/aerogrid/pull/195)
was tested on the earlier barrier `c1a632a`. With a reload FIFO held open,
GNOME 48.7 and KWin 6.3.6 restored both clients and exited. A successor
authenticated on the same socket, hid both clients and restored them.
On [the combined runtime test](https://github.com/accolver/aerogrid/pull/195#issuecomment-7882923336)
at `ef7e516`, a second open of `s.lock` confirmed contention on both desktops
during cancellation and after runtime shutdown. Releasing the lock early
failed the test on both desktops at `12aa1a0`.

### Input and tray observations

- [GNOME 46 gesture failure](https://github.com/accolver/aerogrid/issues/139#issuecomment-7882547451):
  eight pre-cleanup samples showed the pointer at (322, 60), mode 0, no
  window owner and no button press. Hiding Overview before allocation on
  Shell 48.7 reproduced that signature. On the [same forced schedule](https://github.com/accolver/aerogrid/pull/113#issuecomment-7882938348),
  `4a41c16` passed all six gestures, as did an unmodified run. The separate
  [Mutter grab timeout](https://github.com/accolver/aerogrid/issues/42#issuecomment-7882936600)
  occurred **after** a valid target and button press. On [the GTK fixture
  at `f08a857`](https://github.com/accolver/aerogrid/pull/209), all six
  gestures passed under normal and delayed dispatch on Shell 48.7.
- [Plasma 6.3.6](https://github.com/accolver/aerogrid/issues/168#issuecomment-7882509103):
  the sender of a real panel click on an inert test item matched the
  `org.kde.plasmashell` owner, distinct from the watcher. This establishes
  the observed sender. On [the authorization candidate at `52e5b51`](https://github.com/accolver/aerogrid/pull/203),
  a panel Quit restored both original windows and their flags before
  disconnect recovery, issued one `RestoreAll` and removed the journal
  and socket. Private-bus tests covered host replacement. [Local integration
  `f258680`](https://github.com/accolver/aerogrid/issues/168#issuecomment-7884701524)
  repeated panel Quit, crash recovery and runtime lock handoff with
  [reconnect fencing](https://github.com/accolver/aerogrid/pull/222).
  The old 500 ms cap ended cleanup before registration returned; the fixed
  test held registration for 650 ms within the original shutdown deadline.

### Integrated checks and latency

Local integration `80e0bf6` passed 49 release Xvfb tests, 162 Rust 1.85
adversarial tests, four browser fixture tests and both KWin crash-journal
scenarios. With 50 tiles across 15 GTK clients opened after connection,
KWin preserved exact frames and focus over 100 measured switches each way.
CLI p95 was 1.632/1.462 ms, peak private memory 10,208 KiB and idle CPU
zero ticks over 60 seconds. The [new X11 endurance campaign](https://github.com/accolver/aerogrid/issues/33#issuecomment-7881596314)
on this revision has no final result yet.

[Three pre-mapped runs on `f9a07f3`](https://github.com/accolver/aerogrid/issues/147#issuecomment-7881845929)
used the original 50-window cadence. All 612 transitions preserved identity,
geometry, visibility, focus and journal state. Workspace 2/1 CLI exit p95
was 2.054/2.333, 1.641/1.456 and 1.852/2.151 ms. Peak private memory was
10,328 KiB; all three 60-second idle samples recorded zero ticks at 100 Hz.
The shared host was 30–33% busy. Earlier latency misses remain unexplained.

[GNOME `f994a6d`](https://github.com/accolver/aerogrid/pull/169#issuecomment-7881524879)
also tested disabling shortcuts before a pending correction could be sent.
All 130 Rust 1.85 adversarial cases, ten transport tests and four GNOME
46/48 GTK/Qt recovery runs passed. [The native fixture at `ebd7b2c`](https://github.com/accolver/aerogrid/pull/169#issuecomment-7881904143)
passed ten Shell 48.7 checks, including grab release, a distinct replacement
actor, bare H, Escape and restored Alt+S. Queue saturation was tested on the
private transport separately.

On `cef3b3e`, [Debian Chromium](https://github.com/accolver/aerogrid/actions/runs/49896172521/job/153769961326)
passed, but [Chrome](https://github.com/accolver/aerogrid/actions/runs/49896136975/job/153769834038)
timed out at `move B` in the single-tab case, before the `remap B` probe.
The two timeouts do not establish a common cause.

## Linux candidate evidence (base `2c2512c`, 2026-12-16)

These checks used separate PR heads, not a single release artifact.

- **X11:** [#84](https://github.com/accolver/aerogrid/pull/84) forced real
  `BadAtom` failures on lifetime write and readback, interrupted adoption,
  shutdown and topology refresh, and held a redirect through watchdog replay.
  All six cases passed 100 times each at `0204a9d`. [Hosted Linux](https://github.com/accolver/aerogrid/actions/runs/49834194766/job/153550022140)
  passed both feature modes. `8622fdc` fixed the harness's Rust 1.85 syntax
  and passed the [MSRV check](https://github.com/accolver/aerogrid/actions/runs/49836971443/job/153559904572).
  [Combined integration](https://github.com/accolver/aerogrid/pull/84#issuecomment-7776335315)
  passed 39/39 release tests including reversal and click-focus coverage.
  A later [minimize race](https://github.com/accolver/aerogrid/issues/136)
  did not recur in 32 ordinary reruns. A deterministic Xvfb test used a sibling
  configure to confirm that a stale show restored a client after minimize.
  The isolated `b1cb79f` follow-up also reproduced a dock reclassification
  bypass and [false focus receipt](https://github.com/accolver/aerogrid/issues/146#issuecomment-7782240981).
  [PR #158 at `0a7402e`](https://github.com/accolver/aerogrid/issues/136#issuecomment-7783316485)
  passed 43 release Xvfb tests, 100 constrained minimize reversals and
  100 client/RPC crash trials. Stable and Rust 1.85 passed 28 X11 L4
  and 16 reversal tests, including focus-before-unmap ordering, held-button
  interruption and subsequent drag geometry. [Combined `12892b7`](https://github.com/accolver/aerogrid/issues/155#issuecomment-7783191682)
  passed 49 release Xvfb tests, 145 Rust 1.85 L4 tests, four browser
  fixture tests and seven private Wayland transports.
  The fullscreen quarantine control at `f389703` passed all 16 native
  reversals and 28 X11 L4 tests locally. Hosted [Ubuntu](https://github.com/accolver/aerogrid/actions/runs/49888849704/job/153744281827)
  and [Rust 1.85](https://github.com/accolver/aerogrid/actions/runs/49888849704/job/153744281821)
  passed. The [negative control](https://github.com/accolver/aerogrid/issues/155#issuecomment-7783523914)
  at `15ef911` dispatched the sibling retry 50 ms early.
- **Wayland:** [GNOME 48 at `b4e09e6`](https://github.com/accolver/aerogrid/actions/runs/49835575202/job/153554976141)
  passed 1× → 2× → 1× primary changes, removal of an occupied virtual output,
  an outstanding client configure and crash recovery. GNOME 46 and KWin
  also passed the [GTK/Qt workflow](https://github.com/accolver/aerogrid/actions/runs/49835575202).
  [KWin at `6293a7f`](https://github.com/accolver/aerogrid/actions/runs/49835815957/job/153555814402)
  restored fresh and pre-existing GTK clients. Lost replies and queue overflow
  were injected separately in QML and private D-Bus tests.
- **GNOME:** [Shell 46 and 48 at `829997c`](https://github.com/accolver/aerogrid/actions/runs/49846385257)
  passed six GTK title-bar cases using virtual Clutter devices. Mutter recorded
  Alt at grab start and its absence at early release. Both Alt moves floated;
  plain drag swapped, Escape restored, resize preserved tiling and disabling
  the bridge mid-grab prevented detachment. [Shell 48 at `b0a141b`](https://github.com/accolver/aerogrid/actions/runs/49842355381/job/153579118082)
  recovered lost minimize and unminimize events while preserving workspace hides.
  [Shell 51.0 at `ee000e8`](https://github.com/accolver/aerogrid/pull/105)
  passed lifecycle, reload, SIGKILL restoration and all six gestures.
- **GNOME re-hide failure:** [A failed run at `213ce43`](https://github.com/accolver/aerogrid/issues/92#issuecomment-7777451512)
  recorded two visible clients and matching journal entries before CLI probes.
  [Hosted collision injection](https://github.com/accolver/aerogrid/actions/runs/49851187203/job/153610591578)
  verified a fresh authorized retry before CLI probes. [#106](https://github.com/accolver/aerogrid/pull/106)
  fixed a separate case where a pointer warp superseded a pending hide without
  a WAL error. Neither identifies the original hosted cause.
  [GNOME 48 at `cf0fce2`](https://github.com/accolver/aerogrid/actions/runs/49864735399/job/153658737967)
  reproduced the symptom after reload, unhide and a new workspace switch.
  Before queries, artifact `17030911008` showed both clients visible at
  native sequence 167 despite two matching entries and WAL sequence 4 → 6.
  This revision included both fixes but lacked the newer disable/reconnect work.
  [Instrumented runs at `abe0570`](https://github.com/accolver/aerogrid/actions/runs/49869743345)
  passed. No failing trace yet distinguishes a missing hide from a later show.
- **Recovery integration:** [Tree `e4b1892`](https://github.com/accolver/aerogrid/pull/116#issuecomment-7779516894)
  passed 39 release X11 and six private Wayland transport tests. Adding
  [GNOME move-failure handling](https://github.com/accolver/aerogrid/pull/121#issuecomment-7779820207)
  produced local tree `a64122b`, which passed GNOME 46/48 GTK and Qt
  lifecycle, disable refresh, WAL collision and SIGKILL tests. These runs
  did not cover delayed hides after a visible snapshot or rapid reconnect.
  [Follow-up `e005b95`](https://github.com/accolver/aerogrid/pull/116#issuecomment-7781502678)
  covered both cases on private GNOME 46/48 GTK and Qt, including collision
  and SIGKILL recovery. All six hosted Wayland jobs passed. A separate
  [rejected re-hide](https://github.com/accolver/aerogrid/issues/138) still
  discarded valid replies from an earlier show in the combined test.
  [PR #156 at `bdbee53`](https://github.com/accolver/aerogrid/pull/156)
  passed nine transport tests, 118 Rust 1.85 L4 tests and four GNOME 46/48
  GTK/Qt recovery runs. [Modal tests at `aa66393`](https://github.com/accolver/aerogrid/issues/152#issuecomment-7783484394)
  covered stale replay rollback, rejected foreground admission and urgent
  exit. These tests did not establish delivery under sender saturation.
  [PR #169 at `4e3b01c`](https://github.com/accolver/aerogrid/issues/153#issuecomment-7784139674)
  passed 127 Rust 1.85 L4 tests, ten private transports and four GNOME 46/48
  recovery runs. [Sender saturation](https://github.com/accolver/aerogrid/issues/161)
  separately reproduced a missing correction after all 256 frames drained.
- **GNOME mid-show crash:** [Local `47084f7`](https://github.com/accolver/aerogrid/issues/35#issuecomment-7784242266)
  blocked a delivered show before native dispatch, then killed the daemon.
  Five runs each on GNOME 46.0 and 48.7 retained journal sequence 2.
  The disconnect timer restored exactly one target in each trial, with
  zero observed changes to the visible control.
- **Plasma:** [KWin 6.3.6 at `3b0c42f`](https://github.com/accolver/aerogrid/pull/100#issuecomment-7777809759)
  passed eight script replacements and four SIGKILL recoveries across two
  hosted jobs. Unhiding pruned the previous journal generation; the next
  hide advanced it. [KWin 6.6.4](https://github.com/accolver/aerogrid/issues/31#issuecomment-7778410106)
  passed both native adoption modes with extracted Ubuntu packages.
  KWin 6.6.7 at `c136747` passed both adoption modes, eight script replacements
  and four SIGKILL recoveries across the [branch](https://github.com/accolver/aerogrid/actions/runs/49857360308)
  and [PR](https://github.com/accolver/aerogrid/actions/runs/49857398374) workflows.
  [KWin 6.3.6 Qt at `d733bfa`](https://github.com/accolver/aerogrid/issues/134)
  left both clients visible in samples 18–168 after restoration. No final
  journal was captured. The timeout did not recur in 19 private lifecycles
  or either hosted KWin job at `9e2f734`; an induced failure verified capture
  before CLI queries.
  [Combined `163bb9d`](https://github.com/accolver/aerogrid/issues/124#issuecomment-7782374451)
  passed eight private KWin configure tests on Rust 1.85. Fresh and
  pre-existing GTK clients on KWin 6.3.6 passed re-hide and SIGKILL recovery.
  The first launch used a GNOME-only root without `kwin_wayland`; the
  successful runs used the extracted KWin runtime.
  [PR #157 at `cbf42b5`](https://github.com/accolver/aerogrid/pull/157)
  added a ninth regression for a matching tagged frame after the 250 ms
  bridge sweep. All nine and both KWin 6.3.6 lifecycle cases passed.
- **KWin shutdown without a bridge:** After SIGKILL on KWin 6.3.6, the
  compositor restored both clients. A fresh daemon with no KWin owner
  and zero managed windows then deleted their two-entry journal on SIGTERM
  at `cbf42b5`. [PR #170 at `ef65b04`](https://github.com/accolver/aerogrid/issues/163#issuecomment-7784242290)
  preserved the file byte-for-byte. This test covers loss of recovery
  evidence after a restart, not failure to restore a live window.
- **Two-window release benchmark:** [408 transitions at `79ef5e2`](https://github.com/accolver/aerogrid/issues/32#issuecomment-7779116624)
  included warmups. Worst-direction CLI p95 was 1.369 ms on GNOME 48.7
  and 1.744 ms on KWin 6.3.6. Peak sampled private memory was 8,204 and
  9,428 KiB respectively. Both daemons used zero CPU ticks during separate
  60-second idle samples. These measurements do not isolate dispatch latency.
- **50-window calibration:** Concurrent launch left [three GNOME windows](https://github.com/accolver/aerogrid/issues/127)
  at their initial size. [KWin restored all frames but lost focus](https://github.com/accolver/aerogrid/issues/126#issuecomment-7780491535)
  on the second return even with all documents mapped before daemon startup.
  Neither failed trial qualifies for latency reporting.
  After [first-frame admission at `21bb065`](https://github.com/accolver/aerogrid/issues/32#issuecomment-7781595802),
  concurrent launch on GNOME 48.7 tiled all 50 windows across 15 GTK processes
  with stable focus. CLI p95 was 1.323 ms entering workspace 2 and 1.385 ms
  returning to workspace 1 (100 timed switches each). The 100 ms observer
  samples provide upper bounds only.
  On KWin 6.3.6, `0edcfd5` preserved focus across 102 round trips in
  each launch mode. [Pre-mapped CLI p95](https://github.com/accolver/aerogrid/issues/147)
  missed the 5 ms budget in both directions (6.976/8.606 ms), despite
  1.728/2.135 ms after concurrent launch. These timings are from a shared host.
  Combined `dbeb088` passed both native recovery scenarios and concurrent
  launch with 50 exact tiles. CLI p95 was 1.918/2.079 ms, peak sampled private
  memory 10,072 KiB and idle CPU zero ticks over 60 seconds. This run did
  not inject nested minimize notifications or refused activation (#150, #151).
- **Applications:** [#87](https://github.com/accolver/aerogrid/pull/87) ran
  Firefox ESR four times on private Xvfb, including tab detachment. Hosted
  [Google Chrome 158](https://github.com/accolver/aerogrid/actions/runs/49836545338)
  passed tab shortcuts, file chooser, stalled-client focus, workspace remapping
  and watchdog recovery. Local Debian Chromium lacked a usable sandbox.
  [Hosted Debian Chromium 156.0.8078.149](https://github.com/accolver/aerogrid/actions/runs/49893893765/job/153761872249)
  passed cold adoption and both tab merge scenarios at `e9bc69c`. Each of
  five stable samples verified three renderers with nested PID namespaces,
  no new privileges, zero effective capabilities and extra seccomp filters.
  [Google Chrome 158](https://github.com/accolver/aerogrid/issues/171)
  separately timed out on remap B after a client stall at the same revision.
  [Both Chrome merge modes](https://github.com/accolver/aerogrid/actions/runs/49845773342/attempts/1)
  passed once; a repeat failed before dragging ([#102](https://github.com/accolver/aerogrid/issues/102)).
  Subsequent [title snapshot](https://github.com/accolver/aerogrid/actions/runs/49856394929),
  [resource cleanup](https://github.com/accolver/aerogrid/actions/runs/49858510781)
  and [startup deadline](https://github.com/accolver/aerogrid/actions/runs/49859617077)
  revisions passed cold adoption and both merge modes with document identity
  and watchdog checks. The original selection failure remains unexplained.
  [VSCodium at `969b76f`](https://github.com/accolver/aerogrid/actions/runs/49839157289)
  passed native chooser, stalled-client focus, workspace and recovery checks.
- **Linux IPC:** [Ubuntu at `3ef238d`](https://github.com/accolver/aerogrid/actions/runs/49863226204/job/153653355802)
  verified a same-UID authenticated RPC and cross-UID rejection on both ends
  of a deliberately group-accessible fixture socket. The rejected client sent
  zero bytes. All seven security jobs passed on this revision.
- **Packaging:** [Debian, Fedora and Arch](https://github.com/accolver/aerogrid/actions/runs/49835828877)
  built and verified offline payloads at `64640dd` after excluding vendored
  manifests from `dh_clean`. Debian's generated service enablement guard
  was checked. No login session or published release archive was tested.

## X11 delayed replacement regression (#50, #200)

Run `cargo test --locked -p aero-daemon --test l5_linux_x11_e2e -- fullscreen_recovers workspace_churn`.
The fullscreen test runs a second private Xvfb daemon with a test-only
`rename` interposer (requires `cc` and an executable temporary directory).
It holds the fullscreen replacement before rename and the two-tile replacement
after rename until the original plan reports a deadline without dispatch.
Both switches target an empty workspace so incoming shows cannot change the
coverage. A newer plan must report `reused=true`, ACK and dispatch while
the physical journal retains the delayed sequence and exact marked entries.
Check fullscreen restoration on switch-back and selective two-tile recovery
after SIGKILL. The ordinary populated-workspace churn test runs separately.
These controlled delays do not distinguish filesystem stalls from scheduling.

## X11 delayed acknowledgement `2c2512c` → `b949395` (#48, #50)

`cargo test -p aero-daemon --test l4_adversarial x11_late_wal_ack`
failed before the fix: a real exclusive-create collision aborted the first
hide, and the retry atomically published sequence 2 before its acknowledgement
timed out. The journal named the outgoing tile, but the backend still showed
it and no new plan arrived. With the change, the tile stays visible through
499 ms and only a separately authorized sequence 3 hides it. This demonstrates
one mechanism for the observed mismatch, not the cause of the hosted runs.

On Linux the focused `x11_` L4 suite passed 21/21, including an injected
writer panic and a fresh pointer-warp plan after automatic retry exhaustion.
Both isolated Xvfb cases
(`fullscreen_recovers` and `workspace_churn`) passed. Failure reports now
include the worker's last hide disposition and verified show generation,
pending Brain state, and the most recent coordinator failure class. Compare
plan IDs before attributing a global WAL failure to a particular client.

`cargo xtask check`, `cargo xtask security` (cargo-deny and Opengrep),
`cargo machete`, and `cargo build --release --locked --bin aerospaced --bin aerospace`
passed. `cargo test --release --locked -p aero-daemon --test l5_linux_x11_e2e`
passed 27/27. With the same release test executable, four concurrent runners
on CPUs 0 and 1 each used `--test-threads=2 fullscreen_recovers workspace_churn`.
All 100 pairs passed, including 100 churn SIGKILL/watchdog restorations.
Independent follow-up review confirmed that exhausted automatic retries
do not prevent an independently required plan from reconciling a hide.

## Baseline `561cf3ec8a0f84a90ffe12429ce914107eefcdd2`

Debian 13 (trixie), Linux 6.18.54-Unraid x86_64, Rust/Cargo 1.100.1.
No desktop session, DISPLAY, Wayland socket, physical monitor or scaling
configuration. Xvfb RANDR/XTEST: 1920×1080 and dual virtual 1920×1080,
integer coordinates. Private D-Bus available. No GNOME Shell, KWin,
Docker, Podman, QEMU or /dev/kvm. Hosted [CI](https://github.com/accolver/aerogrid/actions/runs/49731251845)
and [desktop validation](https://github.com/accolver/aerogrid/actions/runs/49731251791) passed.

| Command / scenario | Result |
|---|---|
| `cargo xtask check` | PASS |
| `cargo xtask security` | PASS built-ins, cargo-deny and Opengrep. cargo-audit, Gitleaks and zizmor unavailable locally; [hosted security](https://github.com/accolver/aerogrid/actions/runs/49731251842) passed |
| `cargo machete` | PASS |
| `cargo test --locked -p aero-daemon --test l5_linux_x11_e2e` | PASS 13/13 |
| `dbus-run-session -- cargo test -p aero-backend-linux-wayland --test dbus_integration` | PASS 6/6 transport tests |
| `bash tests/e2e/linux-wayland/run-headless-wayland-e2e.sh` | PASS JS, bus, link checks; ESLint, shexli, qmllint unavailable locally |
| `bash tests/e2e/linux-wayland/run-compositor.sh gnome` / `kde` | BLOCKED locally; use hosted virtual compositors |
| CPU contention, debug X11 binary, `taskset -c 0` with five concurrent `workspace_churn ewmh_desktops_workarea` pairs | PASS 40/40 pairs; no spontaneous recurrence |

## Transient publication failure

The [Ubuntu failure](https://github.com/accolver/aerogrid/actions/runs/49705462021/job/153112865727)
did not record the precise cause. The following is a confirmed route to
similar symptoms, not proof of a hosted timeout.

* FAIL before fix: `x11_transient_wal_failure_retries_once_without_another_command`
  emitted zero replacement plans. `x11_fullscreen_recovers_after_first_wal_write_collision`
  reserved the first temporary filename in a private 0700 directory. After
  three seconds the real client was still `VIEWABLE` and the WAL absent.
  The failed write correctly prevented the unmap; no uncovered hidden client
  was observed in this reproduction.
* X11-only change in the shared Brain: a current async failure permits one
  fresh solve after 100 ms. A new WAL commit is mandatory. Keep the warning
  and uncertain ownership. No change to other backends' retry behavior,
  wire protocol, file schema or coordinator deadline.
* `x11_warp_only_replacement_must_not_lose_unhide` passed even before
  the fix: the existing carry-forward preserved unchanged targets. Check
  native remapping, fullscreen dimensions, hidden atoms and exact journal
  membership separately in the Xvfb suite.

## [PR #66](https://github.com/accolver/aerogrid/pull/66) `3060b2663d79da9829812d6276e095fbed96622b`

PASS `cargo xtask check`, `cargo xtask security`, `cargo machete` and
`cargo test --release --locked -p aero-daemon --test l5_linux_x11_e2e` (14/14).
Independent design review required a bounded budget and preserving uncertain
ownership. Implementation review found that expiry during lock could lose a
retry. Reproduced with `x11_failed_rehide_after_cancelled_show_retains_restore_ownership`,
fixed and re-reviewed. Persistent-failure and supersession assertions extend
beyond the focus deadline. No remaining high findings for this change.

Run the release test executable from Cargo's `--message-format=json`
`executable` field with `taskset -c 0,1` and the four filters below, 50
invocations with four concurrent processes. An initial launcher parsed
stderr incorrectly; its empty runs are excluded. Verified four passes per
invocation on the corrected post-review run.

| Filter | Result |
|---|---|
| `workspace_churn` | PASS 50/50 post-churn SIGKILL |
| `crash_before_remap` | PASS 50/50 SIGKILL with server grab after union publication |
| `fullscreen_recovers` | PASS 50/50 collision trials, four hide/restore pairs each |
| `ewmh_desktops_workarea` | PASS 50/50 pager, fullscreen and minimize |

100/100 forced crashes across two points, with native frames, visibility,
control notifications and journal cleanup checked. Other points remain open.
Hosted [push](https://github.com/accolver/aerogrid/actions/runs/49738872760)
and [PR](https://github.com/accolver/aerogrid/actions/runs/49738903955)
job logs confirmed original GTK frames after SIGKILL: **GNOME Shell 46.0
2/2; KWin 6.3.6 4/4** (new and existing clients). These are headless native
checks, not physical gesture, lock or hotplug evidence.

### Private staging and empty-session performance

PASS `cargo build --release --locked --bin aerospaced --bin aerospace`,
`make -f packaging/linux/debian/rules override_dh_auto_install` from an
empty temporary directory with source `packaging`, `bridges` and `target`
linked in. Private HOME, XDG paths and `dbus-run-session`; staged CLI
reported 0.1.0. `aerospace install-bridge gnome` and `aerospace
install-bridge kde` each ran twice. Six files matched the staged package
byte for byte. `aerospace config --config-path` selected the test dotfile
with `cmd-h=[]` and Alt workspace bindings. SIGTERM exit 0, staging
removed, dotfile unchanged. NOT TESTED: package transactions, actual
service activation, rollback across versions. `dh`, `rpmbuild`, `makepkg`
are absent locally.

300 fresh processes per query on an empty 1920×1080 Xvfb, untimed workspace
returns. CLI p50/p95/p99 ms: `list-modes --current` 0.492/0.553/0.595;
`workspace 2` 0.501/0.584/0.608 (PASS p95 <5 ms). Native convergence is
separate. Idle over 60 s: 5592 KiB private, 16 descriptors, 15 tasks
unchanged; **FAIL CPU 0.133%** vs <0.1%. Not the 50-window memory gate.

### Native layout follow-up `0a42e02`

PASS `cargo test -p aero-daemon --test l5_linux_x11_e2e x11_populated`
and the release suite. Two X11 clients returned exactly to 960×1080
after a live gap reset. With left/right/top/bottom 10/30/16/24 and
horizontal/vertical inner gaps 12/20, horizontal tiles were 934×1040 and
vertical tiles 1880×510. Invalid TOML returned exit 2 and a TOML diagnostic;
a new horizontal solve retained the prior gaps. Independent review led to
the explicit error code and diagnostic checks.

### Deadline scheduling follow-up

After building both release binaries above, run
`dbus-run-session -- python3 tests/e2e/linux-x11/idle.py`.
The same 60 s harness failed before the guard on `3060b26` (0.1167% CPU,
36 surviving-thread schedules/s). The actor used to wake every 50 ms to
check whether a deadline existed. The shared change guards the timer at
selection time on every platform. Only the actor changes deadline state;
an incoming message re-evaluates it. Timeout values, missed-tick policy
and the separate shutdown signal are unchanged.

PASS after guard: 0 CPU ticks (below accounting resolution), 0 surviving
thread schedules/s, 4372 KiB private, 16 descriptors, 15 tasks unchanged.
Scheduler runs exclude departed threads and are not a hardware wakeup count.
CLI p50/p95/p99 ms: `list-modes --current` 0.955/1.080/1.152;
`workspace 2` 0.938/1.034/1.068. Empty display only. Release Xvfb 15/15.
Independent review requested a real actor test in addition to simulated
deadlines: the Unix socket test withholds binding feedback until timeout,
checks mode rollback and then restores feedback for successful commands.

### Hosted recurrence at `ce570d2c47191c826c8e4d8a578cba7a5cb7374a`

**FAIL** [Ubuntu verification](https://github.com/accolver/aerogrid/actions/runs/49740622023/job/153228379353):
13/15 Xvfb tests passed. On churn turn 0 both tiles and the control were
visible with correct geometry, but the journal at sequence 5 already listed
the control. The fullscreen collision test also found a visible client with
its expected entry at sequence 5. A journal entry alone cannot prove hide
dispatch. L3 passed. Locally, 100/100 debug pairs passed (four concurrent
invocations of `taskset -c 0 <test-executable> workspace_churn
fullscreen_recovers --test-threads=2`). The hosted trigger remains open.

### KWin stream isolation [PR #68](https://github.com/accolver/aerogrid/pull/68) `edc31aeb0baa682b677ac1a79207743cc7c54210`

Separate branch based on `561cf3e`. Reproduced stale feedback, delayed poll
takeover, and replay of a retired snapshot over private D-Bus. After fixes,
`dbus-run-session -- cargo test -p aero-backend-linux-wayland --test dbus_integration`
passed 6/6 including a queued-command control. Independent review identified
the snapshot replay and confirmed the fix. Workspace, security and dependency
gates passed. `bash tests/e2e/linux-wayland/run-headless-wayland-e2e.sh`
passed with isolated ESLint and shexli tools (`PYTHONPATH=/tmp/opencode/ag-shexli`
required locally); qmllint unavailable. Both [push](https://github.com/accolver/aerogrid/actions/runs/49741699384/job/153231673352)
and [PR](https://github.com/accolver/aerogrid/actions/runs/49741724401/job/153231753065)
KWin jobs confirmed both original GTK frames after SIGKILL, 4/4 trials.

### Failed-prune crash point `6e11979`

PASS `cargo xtask check`, `cargo xtask security`, `cargo machete` and
`cargo test --release --locked -p aero-daemon --test l5_linux_x11_e2e`
(16/16). PASS 100/100 runs of `taskset -c 0,1 <release-test-executable>
x11_crash_after_failed_prune` with four concurrent processes. Two clients
were mapped before startup. After adoption, hide and show, a reserved second
temporary file blocked one prune. Inotify observed the third create, and
the verified journal retained exactly one entry. After SIGKILL the watchdog
removed the journal without unmapping, rewriting state or moving either
visible client. Review rejected a synchronous stderr diagnostic; the final
test uses no production instrumentation. Replacement interruption remains open.

PASS [24-hour X11 campaign on `ce570d2`](https://github.com/accolver/aerogrid/issues/33#issuecomment-7881521177):
`AEROGRID_X11_SOAK_SECONDS=86400
cargo test --release --locked -p aero-daemon --test l5_linux_x11_e2e
workspace_churn -- --nocapture`. Final sample: 86,400.009 s, 4,023,120
switches, private KiB 4,840 → 3,600 (peak 5,816), 16 descriptors throughout
and 16 → 17 tasks. The watchdog restored only hidden tiles. This run
predates the integrated candidate and covers X11 only.

### Same-socket takeover interruption `1ebe806`

PASS `cargo test -p aero-daemon --test l5_linux_x11_e2e same_socket_replace`
(2/2), `cargo xtask check`, `cargo xtask security`, `cargo machete`,
and the release Xvfb suite (17/17). PASS 100/100 invocations of
`taskset -c 0,1 <release-test-executable> x11_crash_during_same_socket_replace`
with four concurrent processes. The initial launcher lacked `/bin/kill`;
the final test uses Linux-only dev dependency `rustix` to stop the private
outgoing daemon. Confirmed stopped state, new selection owner, old journal
and hidden client before SIGKILL. Verified adoption, exact restored frame,
selection/EWMH agreement, journal removal, untouched unmanaged control and
clean successor shutdown. The watchdog and successor may race for the lock;
this proves convergence without attributing replay to either. Independent
review found no high issues.

### Lifetime evidence (#46), `19bc65f` based on `7bdc585`

[PR #66 Ubuntu](https://github.com/accolver/aerogrid/actions/runs/49743567432/job/153237717886)
passed at `7bdc585` (21/21 checks overall). The intermittent #48/#50
trigger is still unknown.

On isolated Linux Xvfb at 1920×1080, `cargo test -p aero-daemon --test
l5_linux_x11_e2e x11_replay_` reproduced two failures before implementation:
a surviving PID-less client failed restoration and a same-process replacement
at the exact XID became `VIEWABLE` without requesting a map. Both tests
SIGKILL a private daemon with `--no-watchdog` and replay its verified journal.
The PID-less case also checks restart, exact frame and journal removal.

Independent review prompted additional red tests: `x11_live_` reproduced
inheritance of a previous workspace, lost minimized clients on `--replace`
and delivery of `WM_DELETE_WINDOW` after marker replacement. The takeover
test checks `_NET_CLIENT_LIST`, native iconic state and actual pager activation.
`x11_stale_map_request` caught an old map applied to an unmapped successor.
`x11_map_backlog` then exposed a valid redirected map dropped behind 4200
property events. The worker now defers and revalidates after bounded scans.
Missing, short, oversized and wrong-type properties are covered; a malformed
property does not simulate an X server rejecting `ChangeProperty`.

PASS `cargo xtask check`, `cargo xtask security` (including Opengrep;
cargo-audit, Gitleaks and zizmor unavailable locally), `cargo machete`,
`cargo test --release --locked -p aero-daemon --test l5_linux_x11_e2e`
(25/25). From the Cargo JSON compiler artifact, run the release test binary
50 times with filters `x11_map_backlog x11_stale_map_request
x11_replay_recovers_pidless_survivor x11_replay_does_not_map_recycled_xid_in_same_process
x11_live_minimized_takeover x11_live_recycled_workspace x11_live_close_marker_changed`.
PASS 350/350 cases, including 100 isolated SIGKILL/replay trials (50 survivors,
50 recycled XIDs). Independent re-review cleared the high findings.

### PID-less takeover and late publication `c934ef4` ([PR #69](https://github.com/accolver/aerogrid/pull/69))

PASS `cargo xtask check`, `cargo xtask security` (same local scanner limits),
`cargo machete`, `cargo test --release --locked -p aero-daemon --test
l5_linux_x11_e2e` (27/27), and 100/100 runs of the resulting binary with
`x11_pidless_crash x11_selection_clear` (200 cases). The first PID-less
fixture failed because its journal helper expected the test PID; it now
requires PID/start zero for that case and retains the exact ordinary PID
check elsewhere. Independent review prompted exact WAL/native marker
equality and the precise unresolved-journal diagnostic.

Each pair verifies (1) SIGKILL during ownership transfer with a PID-less
survivor, unchanged marker, exact geometry, untouched control and no
remaining WAL, and (2) a real sealed entry absent from the outgoing actor
snapshot. The latter must survive `SelectionClear` unchanged and prevent
successor startup with exit 2. This injects a durable entry, not a delayed
filesystem syscall.

## Historical endurance

`2b19690` (older than baseline), `AEROGRID_X11_SOAK_SECONDS=86400 cargo test
--release --locked -p aero-daemon --test l5_linux_x11_e2e workspace_churn --
--nocapture`: stopped by operator, **incomplete**. Last sample 27,127.79 s,
1,268,386 switches, private KiB 4700 → 3468 (peak 5700), 16 descriptors,
16 → 17 tasks. Final crash assertions not reached.
