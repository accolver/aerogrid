# macOS daily-driver checklist

The [native validation report](MACOS_NATIVE_VALIDATION.md) records the evidence for [PR #3](https://github.com/accolver/aerogrid/pull/3). On one Retina display, all 14 everyday groups passed twice, including nested overlapping layouts. Ten forced crashes restored all 20 fixture windows exactly. These results cover the tested standard Cocoa windows.

Use the [Aqua runbook](tests/e2e/macos/README.md) in a disposable foreground account or VM. Keep the single-display guard on the existing suite. Use a separate harness for multiple displays. Never use a personal desktop or configuration. When checking off an item, link the tested commit and sanitized evidence, including hardware, run count and observed results.

## P0 · Protect windows during recovery

**Next action** — Exercise loss of identity and incomplete enumeration during startup.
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
- [ ] **Partial recovery.** Startup refused an unresolved real window once. Exercise incomplete AX enumeration, unavailable process or boot identity, permission loss, and reused PIDs and window IDs.
- [ ] **Journal failures.** Truncation, checksum rejection and an obstructed destination passed. Exercise failed replacement of an existing valid WAL, disk exhaustion and error reporting.
- [ ] **Watchdog lifecycle.** Three stalled shutdowns recovered after the worker deadline. Instrument launch ordering, delay the recovery app beyond timeout and try daemon replacement. Check for duplicate restorers, orphan processes and late parking.

## P1 · Multiple monitors and scaling

Requires a second display. Record logical frames, scale factors, primary display and usable work areas before and after each change.

- [ ] Add a multi-display fixture that reports per-screen AppKit frames and matches them to daemon monitor IDs. Check side-by-side and stacked arrangements, including negative coordinates.
- [ ] Test Retina and non-Retina together. Move a nested grid with an accordion child between displays. Verify gaps in logical points, exact partitions, overlap confined to the intended child and no accumulated rounding drift.
- [ ] Switch workspaces independently, move windows and workspaces between monitors, then change primary display. Verify focus, persistent and empty workspaces, and unaffected windows on the other screen.
- [ ] Disconnect and reconnect with visible and parked windows. Test a crash while a display is absent. Verify every window remains reachable, recovery uses a connected display and reconnecting creates no duplicates.
- [ ] Check Dock placement, auto-hide, menu bar and notch against each screen's visible frame. Repeat after sleep and wake. Obtain approval before changing persistent settings.

## P1 · Interactive use and application lifecycle

- [ ] Exercise physical shortcuts, modifiers, repeat, modal entry and exit, alternate keyboard layouts and registration conflicts. Verify `cmd-h = []` swallows the shortcut. CLI binding dispatch alone cannot establish this.
- [ ] Load representative sanitized AeroSpace TOML files. Compare behavior with pinned upstream, including reload under key repeat and invalid configuration rollback.
- [ ] Test native macOS fullscreen and Spaces transitions separately from AeroGrid fullscreen. Verify focus, workspace membership and frames after exit, lock and unlock.
- [ ] Exercise disposable real apps with multiple windows, custom title bars, sheets, dialogs, popovers and utility panels. Check classification, parking and recovery against native observations.
- [ ] Rapidly create, destroy and relaunch windows during layout. Hang one test app while focusing and resizing another. Check for stale AX results, reused IDs, blocked clients, missed raises, notification loops and geometry oscillation.
- [ ] Audit AX thread affinity and registration teardown. Check that startup, normal operation and recovery request no Screen Recording or Input Monitoring permission.

## P1 · Performance and endurance

Use a separately staged release build with its own manual Accessibility approval. Keep the approved test bundle unchanged. Report sample counts and percentiles against [TDD §12.2](TDD.md).

- [ ] Investigate debug idle CPU of 0.38% versus <0.1%. Release CPU also exceeded budget at 0.149% empty and 0.116% with two windows over 60 seconds each. Profile idle wakeups and repeat longer measurements. Measure private memory directly against <40 MB and check growth during an extended session.
- [x] Repeat cold CLI commands. [Release results](MACOS_NATIVE_VALIDATION.md#other-recovery-faults-and-release-performance) met the target at 3.34 ms and 4.35 ms p95 respectively. Debug p95 was 4.83 ms for `workspace 2` and 6.43–8.50 ms for `list-modes --current`.
- [ ] Measure physical hotkey to dispatch (<16 ms p95), Brain transaction (<0.5 ms p99) and journal write (<0.2 ms p99). Record native layout convergence, workspace visibility and kill-to-restore times separately from CLI responses.

## Release candidate gates

- [ ] Verify the [native fullscreen fix](MACOS_NATIVE_VALIDATION.md#native-lifecycle-follow-up) with the reauthorized release build and rerun the recovery, lifecycle and everyday suites on the same signature.
- [ ] Run the 24-hour macOS soak with leak checks, extended fuzzing, security review, permission audit and performance sign-off per TDD §13. A short local fuzz campaign cannot establish endurance.
- [ ] Verify signed and notarized distribution, update behavior, migration instructions and physical multi-monitor sign-off before release.

## Final verification

- [ ] Re-run repository gates, the Swift differential oracle, hosted WindowServer smoke, both everyday passes and at least ten strict crash trials on the final candidate. Retain failure artifacts and verify cleanup after every trial.
- [ ] Resolve critical and high findings with independent review. Update the validation report with remaining limitations and the daily-driver decision.
