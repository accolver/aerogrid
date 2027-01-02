# Browser lifecycle on private X11 (#29)

Run as a non-root user with Python 3, python3-xlib, Xvfb, xauth, dbus-daemon,
GTK, fonts and a working sandbox-capable browser. Pass the actual executable,
not a launcher that forks and exits. The harness creates its own authenticated
display, session bus, HOME, runtime directory and profiles. It uses local
blank HTML fixtures and browser new tabs. Use the default horizontal
tab strip at 1×; the drag coordinates target the second horizontal tab.

```sh
cargo build --locked --bin aerogrid-daemon --bin aerogrid
python3 -B tests/e2e/linux-x11/browser_properties.py
python3 tests/e2e/linux-x11/browser.py firefox /usr/lib/firefox-esr/firefox-esr target/debug/aerogrid-daemon
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerogrid-daemon --adoption-only
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerogrid-daemon
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerogrid-daemon --merge-source multi
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerogrid-daemon --caption-swap
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerogrid-daemon --merge-source direct
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerogrid-daemon --merge-source early-held
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerogrid-daemon --merge-source late-press
python3 tests/e2e/linux-x11/browser.py chromium /usr/lib/chromium/chromium target/debug/aerogrid-daemon --merge-source direct-short
```

## VSCodium on containerized Xvfb (#185)

For the related Code OSS fixture, start the disposable rootless Podman
container with `--shm-size=512m`. Keep `/dev/shm` private; do not share host
IPC or desktop sockets. Run as a non-root user with the sandbox enabled:

```sh
python3 -Bu tests/e2e/linux-x11/code_oss.py /path/to/codium target/debug/aerogrid-daemon \
  --diagnostic-cli target/debug/aerogrid
```

If `new editor` times out **after** `remap A`, check `df -k /dev/shm` during
execution, not just after teardown. A successful remap does not establish
that the Electron renderer can still open an editor.

On Fedora 42 with VSCodium 1.143.17232 and debug daemon SHA-256 prefix
`1b4b851f2f7f`, four runs alternated 63 and 512 MiB free in the same private
512 MiB mount. Both low-space runs passed both remaps, logged `CodeWindow:
detected unresponsive` and timed out on the second `new editor` check. The
lowest sampled free space was 32 and 132 KiB respectively. Both 512 MiB runs
passed the original editor, journal and watchdog checks, restoring both
1920×1080 frames. This is a tested allocation, not a minimum or an explanation
for timeouts during remap.

## Hosted smoke (#85)

`x11-chrome.yml` runs on selected X11 pull-request paths or manual dispatch.
It passes Ubuntu's preinstalled **Google Chrome** executable to the harness's
`chromium` mode. The job fails if Chrome cannot start with its normal sandbox.
Record the logged revision, Chrome version and successful job URL in #85;
the final control-window assertions run after the watchdog message.
This exercises the Chromium engine, not Debian Chromium packaging.

### Debian Chromium (#85)

`x11-debian-chromium.yml` runs on changes to itself or `browser.py`, and on
manual dispatch. The disposable Ubuntu VM supplies the kernel. Before checkout,
`mmdebstrap` installs the Debian 13 userspace from the Debian archive and
security repositories using their signed metadata. Only the runner stages the
harness and daemon. Each invocation of `unshare` mounts a private `/proc` and
drops groups and privileges before starting `tini` and the harness as `browser`.
The VM is the isolation boundary; the chroot supplies Debian libraries and
the distribution's unmodified setuid helper. Chromium selects its sandbox.

`--require-renderer-sandbox` is for a private PID namespace. After each ready
title, two samples must agree on a nonempty set of renderer descendants of
that browser. An unrecognized command line containing a standalone
`--type=renderer` marker fails the check even if other renderers pass.
Every renderer needs a deeper PID namespace, `NoNewPrivs`,
zero effective capabilities and seccomp filter mode with more filters than
the UI process. This samples active isolation at launch, not continuously.
Missing evidence fails the run. Record the revision, Debian package versions,
renderer evidence and job link in #85 only after cold adoption and **both**
merge scenarios pass through their final assertions.

### Workspace move and remap timeouts (#171, #241)

On `b64a1d0` (PR head `e9bc69c`), [Chrome 158 multi-tab](https://github.com/accolver/aerogrid/actions/runs/49893893933/job/153761873024)
passed `move B` and timed out on `remap B`. Single-tab passed through recovery.
On `cef3b3e`, [the next Chrome run](https://github.com/accolver/aerogrid/actions/runs/49896136975/job/153769834038)
timed out at `move B`, before the remap probe could run.
On `f351ba8`, [Debian Chromium](https://github.com/accolver/aerogrid/actions/runs/50627162555/job/156217569989)
passed the single-source merge, `move B` and `remap B`, then timed out
on `remap A` after Alt+1. That run had no snapshot for the return to A.

On failure, `move B snapshot`, `remap B snapshot` or `remap A snapshot`
reports one sequential observation before cleanup. `input` includes
descendants; `active` checks EWMH independently.
`mapped` is the X map state (0 unmapped, 1 unviewable, 2 viewable).
WAL `identity` compares handle, PID, process start and marked hide method
in one entry, not checksum or dispatch success. The probe has a separate
two-second limit. On private Xvfb, `browser_properties.py` withholds
Alt+Shift+2, Alt+2 and Alt+1 in turn. For the last timeout, B still owns
input and fills the screen while A is hidden and journaled. These controls
do not establish the hosted cause.

At `0457252`, [managed Chrome](https://github.com/accolver/aerogrid/actions/runs/50631247783/job/156230307950)
returned focus to full-screen-sized A, but B remained viewable despite being
the sole marked journal entry. Publication alone does not prove hide dispatch.

Pass `--diagnostic-cli target/debug/aerogrid` to a managed merge or caption-swap run to
request WAL timings from the fixture daemon and collect evidence **only on
workspace failure**. After the snapshot, the CLI uses the private socket to
match internal IDs to native XIDs and query the intended hide first (B, A,
B respectively). The three calls share two seconds, with a 64 KiB stdout
limit per call. Only validated worker, timing, plan and error rows are
printed. These are later observations, not an atomic snapshot.

For a matched comparison, keep this fixture fixed. In separate checkouts at
`0457252` and `a5636fa` (#215), build both binaries with the command above.
Run the following from the fixture checkout for each absolute `BIN` directory,
setting `AEROGRID_REMAP_REQUIRE_TIMINGS=1` for the #215 control only:

```sh
AEROGRID_REMAP_BIN_DIR="$BIN" python3 -B tests/e2e/linux-x11/browser_properties.py RemapDiagnostics
python3 tests/e2e/linux-x11/browser.py chromium "$BROWSER" "$BIN/aerogrid-daemon" \
  --diagnostic-cli "$BIN/aerogrid" --merge-source single
```

Repeat with `multi` and record both revisions and browser version. The
baseline ignores `AEROGRID_X11_WAL_TIMINGS=1`; #215 retains six attempts.
Match `in_first32=true`, plan and sequence before interpreting the verdict
and `hide_dispatch`. History and last error are daemon-wide. Offsets are
microseconds from submission, not durations to add. The parser also accepts
#247 scheduler suffixes; the browser fixture does not enable scheduler sampling.

### Property snapshot regression (#111)

On `0ba57be` [Chrome restored the multi-tab split](https://github.com/accolver/aerogrid/actions/runs/49854054531/job/153620884198)
then failed reading `_NET_WM_NAME` during Ctrl+PageUp. On private Xvfb,
replacing a 96-byte title with five bytes after the first reply reproduced
the same `GetProperty` error (opcode 20, `BadValue` code 2, offset 10 words,
reported by python-xlib as `BadRRModeError`). The old second request began
past the end of the replacement.

`browser_properties.py` forces that change between real server reads.
Each read must return a complete title at offset zero, first the original
then the replacement. All browser harness properties, including root client
lists and lifetime markers, share a single-request 64 KiB limit. The test
checks the exact boundary, explicit rejection of one excess byte, missing
properties, 32-bit values and propagation of `BadWindow`.

**Hosted baseline:** [run 49836545338](https://github.com/accolver/aerogrid/actions/runs/49836545338)
passed on Ubuntu 24.04 with Google Chrome 158.0.8127.88 at
`48c21a15b2737651d87c5b4a8d7cbe81adf89339`. It covered tab open/close,
the focused chooser `(0,0,1124,822)`, focus during a stopped UI process,
workspace remaps and watchdog restoration. It predates Chrome tab detachment.

The additional XTEST drag must produce a focused third XID from A's process
with the new tab's title and a distinct lifetime. Three consecutive observations
must agree on that client, the restored title of A and three 640×1080 tiles.
Ctrl+W must restore the original pair, split and focus on A. Record the
extended hosted result separately from the baseline.

**First Chrome drag attempt:** [job 153564375443](https://github.com/accolver/aerogrid/actions/runs/49838224330/job/153564375443)
at `c4bb335` timed out with the original pair still tiled and A focused on
the new tab. That run did not establish whether the fixed point hit the tab
or a detachment was canceled. The harness switches back to A's first tab and
requires a pointer click to reselect the new tab by title. It starts the drag with
horizontal motion, then logs the pointer, title match and managed XIDs while
held. Some browsers only map the new client on release; the three-window
checks run after release. No screenshots or raw titles are retained.

**Hosted detachment:** [run 49840030622](https://github.com/accolver/aerogrid/actions/runs/49840030622)
passed with Google Chrome 158.0.8127.88 at `77891ae`. A click at `(395,21)`
selected the second tab. Three 640×1080 tiles appeared at x=0,640,1280;
Ctrl+W restored the split and the watchdog checks passed. This run predates
merge-back coverage.

### Tab selection without pixel sampling (#102)

On `4935efa`, Chrome 158.0.8127.88 passed both merge modes in
[attempt 1](https://github.com/accolver/aerogrid/actions/runs/49845773342/attempts/1).
All four second-tab clicks were at `(395,21)`. The unchanged
[attempt 2](https://github.com/accolver/aerogrid/actions/runs/49845773342/attempts/2)
failed **before dragging** in both modes: the previous fill comparison
found zero changed columns. This is distinct from the swap in #96.

On the exact 960×1080 split, the harness now clicks one frame-relative
candidate `(395,21)` for Chrome or `(382,21)` for Firefox. It requires
the exact new title, then the exact original title via Ctrl+PageUp and
the new title again via Ctrl+PageDown, on the original focused client
with the same two lifetimes and frames. A miss fails without another click.

Local Firefox ESR 153.5.1 controls on private Xvfb:

- In a disposable profile with `toolkit.legacyUserProfileCustomizations.stylesheets`
  enabled, style `.tab-background` in `chrome/userChrome.css` with identical
  `#eee` backgrounds and no border, shadow or outline (`!important`).
  The old check failed with zero changed columns. Both single and multi
  passed through watchdog recovery with this style and with default styling.
- At `a645a07`, caption `720` and first tab `157` failed the click-title
  check. Plus `515` matched the generic new-tab title but failed the
  predecessor check. All three stopped before any drag.

### Local document identity for both drags

On `a645a07`, [run 49848803296](https://github.com/accolver/aerogrid/actions/runs/49848803296)
passed the single-tab source through recovery. Multi-tab failed the first
click-title check before dragging. That log cannot distinguish a changing
new-tab title from a missed click or stale focus.

Ctrl+T/Ctrl+W now runs separately before dragging and again after remapping.
Each drag uses a fresh local document. Its four-number token must differ
between cycles, and the entire native title must match within a cycle.
A failed selection logs one snapshot: actual managed client count and
the two original XIDs' frames, membership, visibility, native input focus
(including descendants), EWMH active status and title/token match flags.
No raw titles or document tokens are logged.

Firefox ESR 153.5.1 passed both modes locally. In separate disposable copies:

- Caption `(720,21)`, plus `(515,21)` and first tab `(157,21)` all failed the
  click-title check before dragging. Only plus lost the original title.
- Alt+L after clicking left A's title and token matching but focus on B.
  Changing the title suffix on page hide preserved the token but failed
  exact title matching. Both failed before dragging.
- Reusing a constant document token failed before the second drag.

### Cold adoption and pointer targeting (#102)

At `e6da3ba` in [run 49851761012](https://github.com/accolver/aerogrid/actions/runs/49851761012),
Chrome took about 9.2 s to map A. The first multi-mode click left A on
its original title with native and EWMH focus and the exact two-tile split.
The subsequent single-mode run passed through recovery. This does not
establish a startup race, overlay or title change.

The first hosted browser session now runs `--adoption-only` under the real
WM. A local page changes its loading title after two animation callbacks.
The sole managed window must have the launched PID, stable lifetime, ready
title, focus and exact 1920×1080 frame. Ctrl+W must yield exit status zero,
an empty managed list and no visible InputOutput root children, including
override-redirect popups. The WM's InputOnly focus window is allowed.

The PR and default `suite=chrome` job then runs `multi`, `single`,
`--caption-swap`, `late-press` and `direct-short` once each, even after an
earlier failure. All six browser steps are required and use separate displays,
buses, homes, profiles and WM processes. Host caches may be warm; these merges do not verify
cold tab selection. To reproduce the original ordering, run multi first
on a fresh runner without the adoption step.

Before each press the pointer's root child must be the expected XID.
Bounds and override-redirect status help identify overlays, but cannot
prove browser-internal hit testing or event delivery. The title and
neighbor checks still decide selection. On Firefox ESR, a 20×20
override-redirect window at `(372,11)` reproduced the old first-title
timeout. The new guard rejected it before pressing. Adoption and both
merge modes passed locally; withholding the ready title or leaving a
visible popup after exit failed adoption.

### Single-click evidence before detachment (#238)

In [the cold `direct` run at `4bc000a`](https://github.com/accolver/aerogrid/actions/runs/50624686661/job/156209899334),
the pre-press child at (395,21) was A. After the selection timeout A still
showed the first title, with native and EWMH focus and the exact split.
This matches the earlier `e6da3ba` symptom during #102, not its removed
pixel-fill check. Neither snapshot says what happened between polls.
`chrome-immediate` keeps `direct` first, without adoption or a retry.
Compare with [ordinary managed selection after adoption](https://github.com/accolver/aerogrid/actions/runs/50624681679);
different runner loads and caches prevent attributing the miss to startup.
No drag-back occurred in the failed `direct` step.

For a first-launch comparison without AeroGrid, dispatch
`suite=chrome-cold-independent`. The [previous independent run](https://github.com/accolver/aerogrid/actions/runs/50624686692/job/156209899006)
started with `caption`, then `late-press`, so its `direct` was not cold.
The new mode reads the package version without launching Chrome and runs
`direct` first on a fresh hosted runner. Cold means first invocation in
this job, not guaranteed empty OS caches. Each probe uses sandboxed Chrome
on its own private display, bus, home and profiles.

After setup succeeds, separate `caption` (native move request) and
`late-press` (verified document transfer) controls follow even if `direct`
or the preceding control fails. Each failure stays red. Compare the **first**
`selection click` with managed `chrome-immediate`. A matching miss would
show the symptom can occur without AeroGrid; a pass cannot rule out an
intermittent miss. A selection timeout supplies no drag-back evidence.
If either control fails, treat the gesture comparison as inconclusive.
As in `chrome-independent`, a verified move or transfer is evidence for
`direct`; only the managed immediate suite requires a merge.

Each selection click logs one `selection click` JSON line. Offsets are
monotonic milliseconds from just before XTEST press, not browser event
times. A deferred pointer query checks Button1 alone, coordinates and root
child while held. The harness queues release with the same 40 ms XTEST
delay before waiting for the reply; offsets measure reply observation.
These checks cannot
prove delivery to Chrome or a tab hit. The existing 50 ms polling loop
records the first seven distinct consecutive states and the latest, with
an omitted count. This covers the post-release selection wait in both
cycles across managed, independent and Firefox runs. Samples are not
atomic and can miss brief changes. `pair` covers membership, lifetimes, frames and visibility;
`input` and `active` distinguish native focus from EWMH activation.
`first` and `new` compare entire titles; nonce presence and equality are
separate flags. No title or token is printed. A transient match cannot
replace four consecutive valid samples or the subsequent neighbor checks.

Opt in to `document lifecycle` with `browser.py chromium … --merge-source direct`
or `browser_independent.py /opt/google/chrome/chrome direct`. Both use the
same launch path. Only Chrome A gets `--enable-logging=stderr`; other modes
(including `direct-short`) and B keep their normal controls. At teardown the
harness extracts only tagged `[original|merge, event, ms]` records from a
private 256 KiB memory file. It never prints raw stderr. Each document emits
up to 24 observations: start, visibility, focus, first and second animation
frame callbacks, and pagehide. Milliseconds are relative to **each document**
(`performance.now()` resets on each merge load), not to the click.

`sampled` means some records matched; `unavailable` means none matched.
`capped` means the byte limit or 64-record report limit was reached. Missing
events are unknown in every case. Frame callbacks cannot establish native
tab-strip readiness, Chrome's internal hit target or click delivery.

## Separate merge-back cycle (#29)

For each cycle, an XTEST `m` on A opens a sibling local file in a new tab.
Its script generates a random title on each document load.
The second detachment must produce a different XID and lifetime from the first.
The harness drags the document back to A, crossing below B's tab strip.
It checks the exact original pair and split, A's focus and the same document
title, then switches to the original tab and back before closing the merged
tab. A dropped URL that reloads the page would generate a different title.
The chooser, stalled-process, workspace and WAL checks follow this cycle.

Local Firefox ESR 153.5.1 passed three consecutive full runs on the private
display. The merge source at `(1280,0,640,1080)` returned its tab to A at
`(0,0,640,1080)` across the intervening control. A negative control reloaded
the merged document before switching tabs and failed the title round trip.
The distinct-XID requirement is deliberately strict: a browser that recycles
an XID even with a new lifetime will fail this scenario. Hosted Chrome
merge-back requires a separate run from the detachment evidence above.

### Chrome source-window investigation (#96)

Google Chrome 158.0.8127.88, Ubuntu 24.04, `6687fe6`:

- [Attempt 1](https://github.com/accolver/aerogrid/actions/runs/49841849538/attempts/1)
  timed out waiting for A. The first Chrome startup messages were about
  11.8 s apart. Each browser now has 45 s to produce its first managed
  client, then the usual 12 s for title and focus. Early process exit fails.
- [Attempt 2](https://github.com/accolver/aerogrid/actions/runs/49841849538/attempts/2)
  detached both tabs. On drag-back, XID 6291552 moved from x=1280 to 0
  and retained focus and the merge title. A (6291458) moved from 0 to
  1280 with its original title. B (16777218) stayed at 640. All three
  remained 640×1080. This is a tile swap, not a merge. The run did not
  capture the initiating X11 request.

The hosted Chrome steps use separate profiles and displays and fail independently.
`--merge-source direct` repeats the post-detachment gesture ordering of attempt 2:
after verifying the second detachment, drag back without opening a spare or waiting for
additional settling. The log measures time from verified detachment to
confirmed held press (including the 80 ms XTEST delay), not browser readiness.
This checks the pointer's XID but cannot independently prove a tab hit.
Compare with `single` on the same revision. A difference may reflect timing
or source interaction, but does not identify who initiated a native move.
The manual **`suite=chrome-immediate`** job runs `direct` first, followed by
`early-held` even if `direct` fails. Both require a first-gesture merge,
original split, title round trip and full lifecycle. A swap fails the job.
These experiments track the early interaction in #96 separately from the
mandatory default-speed `late-press` and quarter-duration `direct-short`
merges. There are no gesture retries or fallback outcomes.

On [Chrome 158.0.8127.88 at `6cbd2c2`](https://github.com/accolver/aerogrid/actions/runs/50614331237/job/156177567165),
`single` and `multi` passed. `direct` confirmed the held press 82 ms after
detachment verification. The first observed root event was `_NET_WM_MOVERESIZE`
for 6291554 at (1422,21), direction 8, eight pixels left of the press.
Configure events tracked the drag. The source retained the document and focus
at x=0, A moved to x=1280, and B stayed at x=640. This proves a native move
and swap, not Chrome's internal hit-test result. A tab can be outside its
[hit-test container](https://github.com/chromium/chromium/blob/158.0.8127.88/chrome/browser/ui/views/tabs/tab_container.cc#L1643-L1654)
during [drag-end animation](https://github.com/chromium/chromium/blob/158.0.8127.88/chrome/browser/ui/views/tabs/tab_strip.cc#L749-L776).

Both timing controls omit the spare, like `direct`. XTEST delays are relative:

| Mode | Press delay | Delay to first motion after press | Scheduled first motion |
| --- | ---: | ---: | ---: |
| `direct`, `direct-short` | 80 ms | 16 ms | 96 ms |
| `early-held` | 80 ms | 240 ms | 320 ms |
| `late-press` | 320 ms | 0 ms | 320 ms |

Both controls then move another five 4 px steps left at 16 ms intervals,
finishing the first leg at nominal 400 ms, and follow the same path to A.
The schedule starts after source targeting. Logged elapsed times start at
verified detachment and end at held-pointer checks after press and first leg.
They include setup, X round trips and scheduling; they are not input delivery
timestamps, time since the original release, or animation completion signals.
An early-held swap with a late-press merge supports a press-time effect;
two merges suggest motion timing may matter. Neither result isolates the
browser's internal state or rules out run-to-run variation. Each run must
merge on its first gesture. No control substitutes for a failed `direct`.

[Chrome 158 at `5c38fa9`](https://github.com/accolver/aerogrid/actions/runs/50616564935/job/156184577193)
swapped after direction 8 in `direct` (83/182 ms to held press/first leg)
and `early-held` (84/406 ms). `late-press` (323/404 ms) merged and passed
recovery. The similar first-leg completion times support a press-time effect.

`direct-short` keeps the direct gesture and changes only Chromium A's
launch flags, adding `--animation-duration-scale=0.25`. Chrome 158's
[drag-end animator](https://github.com/chromium/chromium/blob/158.0.8127.88/chrome/browser/ui/views/tabs/tab_strip.cc#L749-L776)
uses a [200 ms default](https://github.com/chromium/chromium/blob/158.0.8127.88/ui/views/animation/bounds_animator.h#L205)
and [SlideAnimation](https://github.com/chromium/chromium/blob/158.0.8127.88/ui/views/animation/bounds_animator.cc#L202-L208).
The [compositor reads the scale](https://github.com/chromium/chromium/blob/158.0.8127.88/ui/compositor/compositor.cc#L273-L285)
used by [LinearAnimation](https://github.com/chromium/chromium/blob/158.0.8127.88/ui/gfx/animation/linear_animation.cc#L99-L104),
giving a nominal 50 ms duration. The separate `--force-prefers-reduced-motion`
preference does not set this multiplier. Scaling affects other animations
in A, including before detachment. A merge here alongside a default swap
supports animation sensitivity, not a particular hit test. The fixture does
not measure animation completion or verify the installed build honors the flag.

The two preflight modes click the document tab while a spare is selected.
Default `--merge-source single` closes the spare before the drag and still
requires A to gain focus and the document with no intervening focus command.
`--merge-source multi` leaves the spare open. Before cleanup it requires the
same three windows at their original frames, the document on A and the
spare title on the original source. It records whether A or the source has
focus, explicitly visits A and the source, then closes only the verified
spare. All six managed merge modes must pass the original split, title round trip and recovery checks.

The observer logs root `_NET_WM_MOVERESIZE` messages (x, y, direction,
button, source; direction 8 = move, 11 = cancel) alongside native frame
changes. A request alone does not prove acceptance; absence does not rule
out a client-driven move or a message sent only to the WM. The trace also
includes spare-window cleanup in multi mode and is printed after convergence
or timeout. The managed caption test also prints the trace on failure
while held. A failed pointer check before pressing skips the trace.
If the pointer is over the root with no child, there is no child
geometry to print. Treat these failures as inconclusive for native moves.

Local Firefox ESR passed both modes and retained source focus after
multi-tab transfer. A separate negative control moving the press to the
empty caption (source-relative x=430 instead of 150) produced direction 8,
continuous ConfigureNotify events and the same end-tile swap as Chrome.
The merge assertion rejected it. This validates the observer, not the cause
of Chrome's swap.
Neither a multi-tab pass nor a Firefox pass resolves [#96](https://github.com/accolver/aerogrid/issues/96).

### Managed caption swap (required)

`--caption-swap` presses the settled caption at source-relative (430,21)
using the `late-press` schedule. This is a separate native window gesture;
a merge fails it. Starting with A/B/source at x=0/640/1280, require one
32-bit direction-8 request on the source along the first horizontal path,
followed by native configuration **and** observed source movement while
held. Check the complete event stream for conflicts, cancellation, remaps
and disturbance of B, including movement that was later undone.

Release over A must leave source/B/A in the exact three 640×1080 tiles,
with the original IDs, lifetimes, titles and source focus. A zero button
mask alone cannot exclude a stuck grab. A trusted click on the moved page
must change its random document title; a trusted `r` key must restore it.
Ctrl+W must destroy the moved source and leave B/A in two 960×1080 tiles.
Only then focus A and use the caption fixture's `Alt+Shift+H` (`move left`)
to restore A/B for the existing chooser, stalled-client, remap and kill-9
watchdog checks. This cleanup cannot turn a failed swap into a pass.

### Independent Chrome comparison (manual `suite=chrome-independent`)

In the [no-daemon Chrome 158 run at `327db48`](https://github.com/accolver/aerogrid/actions/runs/50622423129/job/156202834456),
the settled caption requested direction 8 at (1702,21). Both `direct` and
`early-held` requested direction 8 at (1422,21) without AeroGrid, whereas
`late-press` and `direct-short` transferred the document. This distinguishes
an upstream native move request from AeroGrid's response. It does **not**
prove Chrome's internal hit test or resolve #96.

The [Chrome 158 run at `69b7e2a`](https://github.com/accolver/aerogrid/actions/runs/50618299524/job/156189976247)
swapped at default speed (`direct` 83/186 ms, `early-held` 83/408 ms) and
merged with `late-press` (324/406 ms) and `direct-short` (84/182 ms).
To ask whether the same **request** occurs without AeroGrid, select
`chrome-independent` in the X11 Google Chrome workflow. This dispatch builds
and runs no daemon. Normal PRs still require the complete managed suite.

Run each command as an ordinary user with the installed sandboxed Google
Chrome executable. Each process creates its own authenticated private Xvfb,
bus, home and two profiles. It uses Chrome's normal sandbox settings, not
the Debian workflow's separate private-procfs renderer attestation.

```sh
probe() {
  /usr/bin/python3 -Bu tests/e2e/linux-x11/browser_independent.py /opt/google/chrome/chrome "$1"
}
probe caption && probe late-press || exit 1
probe direct
probe early-held
probe direct-short
```

The fixture publishes the same `AeroGridDaemon` check-window name for Chrome's
frame policy, minimal EWMH hints (including `_NET_WM_MOVERESIZE`), normal
`WM_STATE` and separate test lifetime markers. It never selects
`SubstructureRedirect`, grabs input or implements a move. It explicitly sets
geometry and focus during setup, including when the real detached document
appears during extraction. [Chrome 158 at `6d7e655`](https://github.com/accolver/aerogrid/actions/runs/50621090664/job/156198691051)
kept restoring the source to (0,576) at the final held pointer (419,597).
The caption control timed out during setup, before any drag-back.
The fixture places the source once on discovery while held, then checks
size without correcting its origin. After release it waits up to one second for the source's
[X11 ping reply](https://github.com/chromium/chromium/blob/158.0.8127.88/ui/ozone/platform/x11/x11_window.cc#L2427-L2432)
then sets its position once, without resizing or refocusing. This orders
the request behind the release on X11, not behind move-loop teardown or
animation completion. Later browser geometry changes can still fail verification.
The barrier cost is logged and included in release-to-press time; a slow
reply can move a nominally early press outside the transition. There is
no extra settling interval. The original three samples must show the stable A/B/source
layout at x=0/640/1280, each 640×1080, and actual X input focus on the source.
Both genuine detach cycles, document tokens and drag-back schedules use the
same driver as the managed tests. Release times start at the X sync reply.

The settled caption candidate (x=430, y=21 relative to the source) must emit
a source direction-8 request during the initial horizontal path and leave all
three tiles and titles intact. The late press at (150,21) must destroy the
source and transfer its exact document to A **before** the fixture restores
the split and focuses A for the title round trip and close. Failure of either
control makes the comparison inconclusive. For the other three probes,
either verified outcome is evidence; missing, conflicting or unexpected
events fail the diagnostic. Read `independent result` lines, not just job status.

Direction 8 here demonstrates a native request without AeroGrid, not a swap,
Chrome's internal hit-test result or a guarantee of identical timing. There is
no WM grabbing the pointer after a move request, so later motion and release
can reach Chrome. Duplicate requests and cancellations are inconclusive,
even after a valid initial request. Placement, focus, stacking and configuration
timing can differ. A negative result cannot rule out an interaction with a WM.
These probes never count as managed merges, focus restoration or recovery.

## Observations, 2026-12-16

Daemon revision `2c2512c44186cb22370fc915bf496c87fa534e90`, Debian 13 amd64,
1920×1080×24 Xvfb. Debian trixie `InRelease` verified with `sqv`; package index
and downloads checked against SHA-256. Used `dpkg-deb -x` into a disposable
user directory, including runtime dependencies. With extracted libraries, put
Firefox's own NSS directory first for Firefox only. Set `XDG_DATA_DIRS` to
include the extracted `usr/share`, run `glib-compile-schemas` on its
`glib-2.0/schemas` and `update-mime-database` on its `mime` directory, and
point `FONTCONFIG_FILE` to the extracted fonts. Before the MIME cache was
built, GTK aborted loading an icon on Ctrl+O.

**Firefox ESR 153.5.1esr-1~deb13u1:** four consecutive passes. Firefox logged
`CanCreateUserNamespace() ... EPERM`; no sandbox override was used. Focus
checks require both native X input focus (including descendants) and EWMH
active window. Frames below are root-relative with GTK shadow extents removed.

- A filled `(0,0,1920,1080)`; B took focus at `(960,0,960,1080)` with A at
  `(0,0,960,1080)`. Alt+H focused A. Ctrl+T and dragging the second tab out
  produced a focused third client from A's PID. Frames were 640×1080 at
  x=0,640,1280 and y=0. Ctrl+W removed that client and restored the split.
- Ctrl+O focused a managed transient of A at `(0,129,1124,822)` without
  retiling either browser. Escape restored focus to A. With A's UI process
  confirmed stopped, Alt+L focused B. A resumed before moving B to workspace 2.
- Alt+Shift+2 left A full and focused. Alt+2, Alt+1 and Alt+2 remapped and
  focused the incoming window and hid the other. A handled Ctrl+T/Ctrl+W
  again after resume and remap.
- Before SIGKILL, A was unmapped, iconic and hidden, with its XID, PID,
  process start time and lifetime token matched to the sole journal entry.
  The watchdog retired the journal and restored A without daemon restart.
  Both original clients were viewable, normal and full-screen-sized; B had
  no unmap, state-property write or frame displacement during recovery.

**Chromium 156.0.8078.79-1~deb13u1:** exited 1 before adoption, “No usable
sandbox!” Unprivileged user namespaces were unavailable and a user extraction
cannot supply a root-owned setuid helper. Rerun on a sandbox-capable host
([#85](https://github.com/accolver/aerogrid/issues/85)).
Physical desktops, hardware shortcuts and IDE coverage remain open in #29.
