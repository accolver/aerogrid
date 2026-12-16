# Desktop release validation: operator sessions

Run these sessions separately on the same release candidate. Start with **A**:
it reproduces two known failures. Schedule the other sessions independently.
Use disposable logins, test documents and a clean browser profile. Record the
SHA, build type, OS/compositor version, screen IDs, layout, resolutions,
scales and primary display. Save the original arrangement for cleanup.
Keep a second login or SSH connection available to collect evidence.

## A. Mac docking and crash recovery (30–45 minutes, #8, #9, #13–15)

1. Follow the [Aqua setup](tests/e2e/macos/README.md). Use three extended
   screens with the primary on the left, removable 1× panel in the middle
   and 2× panel on the right. Stage the release bundle once, grant it
   Accessibility and set `AEROSPACE_E2E_APP_DIR` to its containing folder.
   Run over SSH as the foreground user. Save console output per trial.
2. Run `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --multi`
   as the connected baseline. Resolve any setup failure before continuing.
3. Run `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --multi-unplug`.
   Disconnect **only** the middle display at the prompt. Do nothing during
   recovery. Reconnect the same cable only at the reconnect prompt. Each
   physical action has a three-minute deadline. The fixture handles SIGKILL.
4. Check `BEFORE`, `RESTORED`, `FRAME CHANGE` and `RECONNECTED`. Require one
   exposed column at the journaled position before the crash, unchanged
   controls, four reachable original windows after recovery **and** after
   reconnect, no duplicate IDs, no stale journal or remaining process.
   A setup timeout is inconclusive. Preserve the failure directory, including
   `parked.json` and `first-inaccessible.json` if present. Record which phase
   failed. Repeat three complete trials after each fix.
   Repeat step 3 with `AEROGRID_SETTLED_UNPLUG=1` on a portrait middle
   panel taller than both neighbors. Require the same results after the
   full-height frame settles before hiding. Track failures in [#8](https://github.com/accolver/aerogrid/issues/8).
   For the opt-in minimize trial, follow the [physical test instructions](tests/e2e/macos/README.md#operator-assisted-unplug-and-crash-recovery).
   Require the original portrait frame and a confirmed minimized record
   before unplug. Retain the one-column assertion for corner-parked windows.
   Repeat with `AEROGRID_RAPID_TRANSFER=1` for [#55](https://github.com/accolver/aerogrid/issues/55).
5. In a separate live session change primary, move the Dock to a side, then
   sleep/wake with a workspace hidden. Restore the original settings. Confirm
   workspace assignments, usable areas, shortcuts and one adoption per ID.

## B. Linux display and session recovery (30 minutes per desktop, #28–31)

Test X11, GNOME and Plasma separately. Use two extended monitors at different
scales where supported. Put one visible editor and one hidden browser on the
removable screen, and a visible control on the primary. Capture native frames
and `aerospace list-windows --all` before and after each action.

1. Disconnect, switch workspaces, reconnect, then change the primary and
   repeat. Confirm focus, reachable title bars, no duplication and correct
   scale on each display.
2. With displays connected, lock/unlock and suspend/resume. Restart the
   bridge in its supported session UI. Check for stuck shortcuts, hidden
   windows and duplicate handlers. Exercise a GTK, Qt and IDE dialog.
3. In a fresh disposable session repeat the disconnect with the daemon
   force-terminated while disconnected. Verify watchdog/bridge restoration
   before reconnect and again afterwards. Preserve the journal on failure.
   Confirm surviving controls do not move during recovery. Restore settings.

## C. Browser and gesture matrix (15 minutes per desktop, #38, #39, #42)

Use two tiled browser windows with disposable tabs. Repeat with Chromium
and Firefox. Record browser version and native vs custom title bar.

- Drag an empty title-bar region normally onto the other tile: swap, no float.
- Hold Alt (Option on Mac) before pressing, begin moving, release the modifier
  first, then drop. Require free movement, sibling reflow and persistent
  floating geometry. Repeat across screens and return with `aerospace layout tiling`.
- Try click-only, resize, and compositor cancellation where supported: no
  detachment. Disable the GNOME bridge mid-move and verify the next move works.
- Drag a **tab** into the other browser's tab strip. Record browser acceptance
  separately from window placement. Plasma currently supports the plain-drag
  control only; track modifier support in #38.

## D. Installation and permissions (clean accounts, #10–12, #25, #34, #44)

Install the signed/package candidate, migrate a sanitized upstream TOML,
restart, upgrade, then roll back. Record prompts, paths, registered shortcuts,
bridge versions and configuration diagnostics. On a disposable Mac VM only,
repeat recovery with Accessibility denied then restored, and with journal
storage on a constrained test volume. Require no new hide after write failure,
retention of unresolved records, and recovery after access returns. Never
fill the system volume. Check that a delayed watchdog cannot affect the next
daemon's windows. Save the journal before any manual intervention.

## Evidence and handoff

For each trial post `issue / SHA / environment / action / expected / observed /
pass, fail or inconclusive / artifact location` on the corresponding
[GitHub issue](https://github.com/accolver/aerogrid/issues). Redact titles,
user paths and tokens. Stop on a stranded window; capture frames, processes
and journal before restoring the desktop. A subsequent pass does not erase
an earlier failure. Run the 24-hour workloads separately (#24, #33).
