# macOS native validation · 2026-12-14

Track remaining work in the [macOS daily-driver checklist](MACOS_TODO.md).

**Scope:** The native measurements below cover PR #3. [PR #4](https://github.com/accolver/aerogrid/pull/4)
changes journal cleanup, startup and watchdog handoff. Its automated checks and
outstanding authorized Aqua trials are tracked in the [P0 recovery checklist](MACOS_TODO.md#p0--protect-windows-during-recovery).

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
