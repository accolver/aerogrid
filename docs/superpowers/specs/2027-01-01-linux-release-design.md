# Linux release validation

Goal: identify and fix reproducible Linux regressions without risking the user's desktop or losing hidden windows. Start at 7fe58e1. Record local modifications separately. Do not publish packages, install services outside disposable test VMs or change the live session.

## Approaches

The user picked parallel reproduction and targeted fixes followed by a single integrated run. Running the entire matrix first would give a broader baseline but require repeating expensive native tests after every fix.

## Workstreams (proposed engineering decisions)

- Recovery and KDE: exercise delayed recovery across reconnects. A stale callback must not change a newer hide or consume its retries. Verify KWin replacement and crash restoration against native window state and journal entries. Check #239 closure separately from candidate evidence.
- GNOME and performance: first reproduce the one-shot WAL collision re-hide failure in Desktop run 53177205423. Investigate #92/#260 separately. Correlate writer deadlines, stream identity and observer freshness. Measure 50-window switch p95 against 5 ms. Do not relax deadlines, discard late acknowledgments or authorize late writes.
- X11 and apps: run isolated focus, fullscreen, drag, Chrome and Code OSS cases. Verify visibility, focus and frames after remap. Keep GTK and Qt results separate.
- Displays: run virtual mixed-scale priority reversal and occupied-output recovery. Reserve physical unplug, input and lock/wake checks for the user when isolated tests cannot cover them.
- Release: compare CI formatting, workspace checks, daemon linkage and package validation with repository workflows. Reconcile LINUX_TODO.md against verified issue evidence. A closed issue alone does not prove release readiness.

## Acceptance

Use separate subagents for independent investigations. Coordinate shared changes through one owner. Reproduce before editing behavior, demonstrate a failing regression test, then rerun after the smallest supported fix. Leave unconfirmed causes open. Use disposable sessions only. Preserve existing changes to Cargo.lock, daemon manifest, desktop.rs and settings rules.rs.

Run the integrated matrix from LINUX_TODO.md and LINUX_NATIVE_VALIDATION.md on one clean candidate. Record revision, commands, environment, pass/fail counts and missing prerequisites. Never count blocked tests as passes. Keep release blocked until required evidence exists. Provide exact manual steps and expected results for outstanding hardware gates. Builders choose fixture details and instrumentation based on traces.
