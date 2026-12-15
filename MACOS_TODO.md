# macOS daily-driver checklist

The [native validation report](MACOS_NATIVE_VALIDATION.md) records the evidence for [PR #3](https://github.com/accolver/aerogrid/pull/3). On one Retina display, all 14 everyday groups passed twice, including nested overlapping layouts. Ten forced crashes restored all 20 fixture windows exactly. These results cover the tested standard Cocoa windows.

Use the [Aqua runbook](tests/e2e/macos/README.md) in a disposable foreground account or VM. Keep the single-display guard on the existing suite. Use a separate harness for multiple displays. Never use a personal desktop or configuration. When checking off an item, link the tested commit and sanitized evidence, including hardware, run count and observed results.

## P0 · Protect windows during recovery

These are open review risks. Reproduce each before changing production code. Add a failing regression test for each confirmed bug.

- [ ] **Unhide interrupted by a crash.** Stall one application's Accessibility (AX) worker, request a workspace return and kill the daemon before the write completes. Confirm the journal retains the hidden window until restoration is verified. Keep an already-visible control window at a distinct frame and verify it never moves.
- [ ] **Refused or clamped restore.** Force a write that leaves the window parked. Verify recovery reports failure and retains the entry. Retry after the obstruction clears and verify exact restoration and journal cleanup.
- [ ] **Partial recovery.** Exercise incomplete AX enumeration, unavailable process or boot identity, permission loss and daemon restart. Preserve unresolved entries across startup. Never restore onto a reused PID or window ID.
- [ ] **Journal failures.** Inject write failure, truncation and corruption in private test state. Confirm a failed write prevents hiding, existing recoverable data survives, and errors are reported.
- [ ] **Watchdog lifecycle.** Delay the recovery app beyond the timeout and try daemon replacement. Check for duplicate restorers, orphan processes, stranded windows and stale journals.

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

- [ ] Investigate debug idle CPU of 0.38% versus <0.1%. Measure longer idle intervals with zero and multiple windows. Measure private memory directly against <40 MB and check growth during an extended session.
- [ ] Repeat cold CLI commands. Debug p95 was 4.83 ms for `workspace 2` and 6.43–8.50 ms for `list-modes --current`. Investigate slow calls against the <5 ms target.
- [ ] Measure physical hotkey to dispatch (<16 ms p95), Brain transaction (<0.5 ms p99) and journal write (<0.2 ms p99). Record native layout convergence, workspace visibility and kill-to-restore times separately from CLI responses.

## Final verification

- [ ] Re-run repository gates, the Swift differential oracle, hosted WindowServer smoke, both everyday passes and at least ten strict crash trials on the final candidate. Retain failure artifacts and verify cleanup after every trial.
- [ ] Resolve critical and high findings with independent review. Update the validation report with remaining limitations and the daily-driver decision.
