# macOS daily-driver checklist

The [native validation report](MACOS_NATIVE_VALIDATION.md) records the evidence for [PR #3](https://github.com/accolver/aerogrid/pull/3). On one Retina display, all 14 everyday groups passed twice, including nested overlapping layouts. Ten forced crashes restored all 20 fixture windows exactly. These results cover the tested standard Cocoa windows.

Use the [Aqua runbook](tests/e2e/macos/README.md) in a disposable foreground account or VM. Keep the single-display guard on the existing suite. Use a separate harness for multiple displays. Never use a personal desktop or configuration. When checking off an item, link the tested commit and sanitized evidence, including hardware, run count and observed results.

## P0 · Protect windows during recovery

GitHub: [reconnect](https://github.com/accolver/aerogrid/issues/8) · [parking](https://github.com/accolver/aerogrid/issues/9) · [partial startup](https://github.com/accolver/aerogrid/issues/10) · [disk full](https://github.com/accolver/aerogrid/issues/11) · [watchdog](https://github.com/accolver/aerogrid/issues/12)

**Next action** — Keep resize-before-parking opt-in until [unplug exposure](https://github.com/accolver/aerogrid/issues/59) is resolved. On [5927caa](MACOS_NATIVE_VALIDATION.md#resize-before-parking-on-the-built-in-display), 10/10 connected crashes restored exact frames and 2/2 cable trials preserved reachability. In both cable trials macOS exposed the reduced tile before the crash. Verify hidden workspace isolation and exact size on return in both orientations.

**Native minimization** — Resolve [user re-minimization during a daemon stall](https://github.com/accolver/aerogrid/issues/58) before enabling native minimization by default. Both portrait and landscape failed with the daemon suspended. Repeat the [operator tests](tests/e2e/macos/README.md#operator-re-minimization-during-crash-recovery) and verify interrupted ownership transitions while preserving the existing recovery exit behavior. [Landscape recovery](MACOS_NATIVE_VALIDATION.md#landscape-tiles-and-operator-ownership) passed six cable trials. Track [reconnect](https://github.com/accolver/aerogrid/issues/8) and [rapid sibling transfers](https://github.com/accolver/aerogrid/issues/55).

- [ ] Verify [show requests with zero displays](https://github.com/accolver/aerogrid/issues/52), [superseded shows](https://github.com/accolver/aerogrid/issues/53) and [refused corner moves](https://github.com/accolver/aerogrid/issues/54).

- [ ] **Reconnect after recovery.** On `4e11018`, the watchdog restored reachability while disconnected. Once all processes exited, reconnecting the display returned a window to its previous parked frame. Preserve the existing recovery exit behavior. Repeat `--multi-unplug` from `34597f2` and require every original window to stay reachable without clobbering visible controls.
- [x] **Post-unplug parking on the tested layout.** [Four cable tests](MACOS_NATIVE_VALIDATION.md#docking-follow-up-on-6519274) passed exact one-column placement before SIGKILL. The original failure involved a 502-point-wide window parked at x=−462 against a journaled x=−2543.

Test recovery replacement races and incomplete enumeration on a live process. See the [fullscreen candidate results](MACOS_NATIVE_VALIDATION.md#fullscreen-candidate-results) for the latest release measurements.
The [PR #4 release run](MACOS_NATIVE_VALIDATION.md#pr-4-release-build) on f238c12
passed 10/10 strict crash trials, 14/14 everyday groups twice and three refused-restore
trials. Keep the remaining fault cases open until individually verified.

### Implemented and verified in automated tests

- [x] Reproduced premature journal pruning and false restoration success. Require a matching generation and observed visibility before releasing a parked window. Preserve the record on failed prune or refused movement.
- [x] Added regression coverage for stale acknowledgements, missing process identity, confirmed destruction, partial startup recovery and corrupt journals. Run `cargo test -p aero-backend-macos -p aero-daemon recovery_evidence` to repeat the eight targeted tests.
- [x] Completed independent design and code review. The final review found no critical or high issues. The fixture now counts watchdog refusals only after confirmed daemon exit.

### Native evidence and remaining work

- [x] **Refused or clamped restore.** [3/3 native trials](MACOS_NATIVE_VALIDATION.md#refusal-evidence) verified independent daemon, watchdog and manual refusals, byte-identical retained evidence, exact retry restoration and cleanup.
- [x] **Stopped client during unhide.** [3/3 native trials](MACOS_NATIVE_VALIDATION.md#other-recovery-faults-and-release-performance) verified the responsive pair left the WAL while the stopped pair stayed recorded through SIGKILL. Repeat using `--stalled-unhide` in the [Aqua runbook](tests/e2e/macos/README.md).
- [x] **Control movement notifications.** [Three refusal trials](MACOS_NATIVE_VALIDATION.md#native-lifecycle-follow-up) used per-window AppKit move and resize counters. The control moved during parking and unhide, then reported no changes through recovery.
- [x] **Partial replay and visible windows.** The [replay harness](tests/e2e/macos/partial_replay.py) verified a stalled client, a resumed client and a terminated process against a control moved by 40 points. Private journal fault trials covered unavailable boot identity, missing or mismatched process start time, and an untrusted recovery launch.
- [ ] **Partial startup recovery.** Startup refused an unresolved real window once. Exercise partial AX enumeration while the client remains responsive, permission revocation during operation and actual PID or window ID reuse.
- [x] **Journal replacement.** [Three final trials](MACOS_NATIVE_VALIDATION.md#fullscreen-candidate-results) verified denied replacement of an existing WAL, protection of visible frames, and successful replacement and pruning after writes resumed.
- [ ] **Journal exhaustion.** Verify disk-full handling on a disposable constrained volume and confirm the user-facing error. The read-only directory test does not exercise ENOSPC.
- [ ] **Watchdog lifecycle.** Three stalled shutdowns recovered after the worker deadline. Instrument launch ordering, delay the recovery app beyond timeout and try daemon replacement. Check for duplicate restorers, orphan processes and late parking.

## P1 · Multiple monitors and scaling

GitHub: [primary display](https://github.com/accolver/aerogrid/issues/13) · [hotplug](https://github.com/accolver/aerogrid/issues/14) · [work areas](https://github.com/accolver/aerogrid/issues/15)

See [three physical displays](MACOS_NATIVE_VALIDATION.md#three-physical-displays) for the mixed-scale M4 Pro runs on `4e11018` using `b7fb24e` and the remaining cable risk.

- [x] Compare AppKit frames, spatial monitor IDs and native screen indices in side-by-side and stacked arrangements with negative coordinates.
- [x] Test Retina and non-Retina together. Move a nested grid with an accordion child between displays. Verify gaps in logical points, exact partitions, overlap confined to the intended child and no accumulated rounding drift.
- [x] Move windows and workspaces, switch independently to empty workspaces and check native focus and unaffected tiles. Repeat with an external primary.
- [ ] Change primary during live management and verify persistent workspace assignments through the change.
- [ ] Disconnect and reconnect with visible and parked windows. Test a crash while a display is absent. Verify every window remains reachable, recovery uses a connected display and reconnecting creates no duplicates.
- [ ] Check Dock placement, auto-hide, menu bar and notch against each screen's visible frame. Repeat after sleep and wake. Obtain approval before changing persistent settings.

## P1 · Interactive use and application lifecycle

GitHub: [shortcuts](https://github.com/accolver/aerogrid/issues/16) · [TOML reload](https://github.com/accolver/aerogrid/issues/17) · [wake](https://github.com/accolver/aerogrid/issues/18) · [real apps](https://github.com/accolver/aerogrid/issues/19) · [churn](https://github.com/accolver/aerogrid/issues/20) · [permissions](https://github.com/accolver/aerogrid/issues/21)

- [ ] [Option-drag](https://github.com/accolver/aerogrid/issues/39): test native title-bar movement, ordinary swap, resize, browser tab merging and source-window withdrawal in a disposable Aqua login.

- [x] [Built-in keyboard on b2f073e](MACOS_NATIVE_VALIDATION.md#built-in-keyboard-follow-up) verified focus, layout, modal entry and exit, Command–H suppression and one resize. Option–Shift–J also passed after restoring Raycast and Mouseless.
- [ ] Check the intermittent shortcut failure after a fresh login, alternate layouts and deliberate registration conflicts.
- [x] [Continuous resize on eb7b226](MACOS_NATIVE_VALIDATION.md#continuous-key-repeat) verified two held shortcuts, one tap, release, modifier loss and a mode change on the built-in keyboard.
- [ ] Load representative sanitized AeroSpace TOML files. Compare behavior with pinned upstream, including reload under key repeat and invalid configuration rollback.
- [x] Native macOS fullscreen entry and exit with AppKit notifications, four original frames, focus and workspace membership verified twice on [the fixed build](MACOS_NATIVE_VALIDATION.md#fullscreen-candidate-results).
- [x] One [sleep, lock, wake and unlock cycle](MACOS_NATIVE_VALIDATION.md#sleep-keyboard-and-workspace-stress) with visible and parked windows on b2f073e. Focus was checked after a click.
- [ ] Verify focus before interaction after waking, repeat across manual Spaces changes and check workspace membership and frames.
- [x] Two disposable TextEdit documents tiled and returned exactly. AppKit sheets, popovers and floating utility panels preserved the original tiles in [native lifecycle tests](MACOS_NATIVE_VALIDATION.md#fullscreen-candidate-results).
- [ ] Exercise custom title bars, modal dialogs, complex third-party apps and crash recovery with real documents created for testing.
- [x] Repeated launch and exit during layout and verified focus and resize of a healthy app while a separate fixture was stopped. See [native results](MACOS_NATIVE_VALIDATION.md#fullscreen-candidate-results).
- [x] [Workspace stress and 10 crash trials](MACOS_NATIVE_VALIDATION.md#sleep-keyboard-and-workspace-stress) on b2f073e. The 18fa105 harness checked all 1,040 transitions and native convergence after each burst.
- [ ] Stress stale AX results, reused IDs, missed raises, notification loops and geometry oscillation over an extended run.
- [ ] Audit AX thread affinity and registration teardown. Check that startup, normal operation and recovery request no Screen Recording or Input Monitoring permission.

## P1 · Performance and endurance

GitHub: [idle CPU and memory](https://github.com/accolver/aerogrid/issues/22) · [latency](https://github.com/accolver/aerogrid/issues/23)

Use a separately staged release build with its own manual Accessibility approval. Keep the approved test bundle unchanged. Report sample counts and percentiles against [TDD §12.2](TDD.md).

- [ ] Investigate debug idle CPU of 0.38% versus <0.1%. Release CPU also exceeded budget at 0.149% empty and 0.116% with two windows over 60 seconds each. The fullscreen build measured about 0.089% in two 90-second samples. Profile wakeups and repeat longer measurements. Measure private memory directly against <40 MB and check growth during an extended session.
- [x] Repeat cold CLI commands. [Release results](MACOS_NATIVE_VALIDATION.md#other-recovery-faults-and-release-performance) met the target at 3.34 ms and 4.35 ms p95 respectively. Debug p95 was 4.83 ms for `workspace 2` and 6.43–8.50 ms for `list-modes --current`.
- [ ] Measure physical hotkey to dispatch (<16 ms p95), Brain transaction (<0.5 ms p99) and journal write (<0.2 ms p99). The [timed release trials](MACOS_NATIVE_VALIDATION.md#fullscreen-candidate-results) measured startup, parking and recovery separately from CLI responses.

## Release candidate gates

GitHub: [soak](https://github.com/accolver/aerogrid/issues/24) · [distribution](https://github.com/accolver/aerogrid/issues/25)

- [x] Verify the [native fullscreen fix](MACOS_NATIVE_VALIDATION.md#native-lifecycle-follow-up) with the reauthorized release build and rerun the recovery, lifecycle and everyday suites on the same signature.
- [ ] Run the 24-hour macOS soak with leak checks, extended fuzzing, security review, permission audit and performance sign-off per TDD §13. A short local fuzz campaign cannot establish endurance.
- [ ] Verify signed and notarized distribution, update behavior, migration instructions and physical multi-monitor sign-off before release.

## Final verification

GitHub: [final suites](https://github.com/accolver/aerogrid/issues/26) · [independent review](https://github.com/accolver/aerogrid/issues/27)

- [ ] Re-run repository gates, the Swift differential oracle, hosted WindowServer smoke, both everyday passes and at least ten strict crash trials on the final candidate. Retain failure artifacts and verify cleanup after every trial.
- [ ] Resolve critical and high findings with independent review. Update the validation report with remaining limitations and the daily-driver decision.
