# Physical Testing Checklist by OS

This document tracks the remaining **physical/live-desktop testing** required for AeroGrid (`v0.3.1`, commit `b5458db`), organized by operating system and desktop environment. It complements [MANUAL_VALIDATION.md](MANUAL_VALIDATION.md) (operator session scripts) and the platform validation logs ([MACOS_NATIVE_VALIDATION.md](MACOS_NATIVE_VALIDATION.md), [LINUX_NATIVE_VALIDATION.md](LINUX_NATIVE_VALIDATION.md)).

> **Before running any test:** record the commit SHA, build type, OS/compositor version, display IDs, resolutions, scales, and primary display. Use disposable logins, clean browser profiles, and test documents. Redact window titles, user paths, and tokens before posting results to the linked issue.

---

## macOS (28 open issues)

### Prerequisites
- Disposable foreground Aqua login (with SSH access for evidence collection).
- Three extended displays for multi-monitor suites: primary on the left, removable `1×` panel in the middle, `2×` panel on the right (plus a portrait middle panel where noted).
- Signed release bundle staged once with `AEROGRID_E2E_APP_DIR` pointing to its containing directory.

### 1. Multi-Display Docking, Hotplug & Crash Recovery (P0)
- [ ] **#8** — *Reconnect after watchdog recovery can strand a window*: run `AEROGRID_DISPOSABLE_AQUA=1 bash tests/e2e/macos/run_e2e.sh --multi-unplug` (and `AEROGRID_SETTLED_UNPLUG=1`). Disconnect only the middle display at the prompt, wait for recovery, then reconnect. Verify all four original windows remain reachable, no duplicate IDs, and no displaced primary-display controls.
- [ ] **#9** — *Reconcile post-unplug parking with recorded geometry*: confirm the parked frame matches recorded geometry after unplug/size change without exposing a wider strip or dropping recovery evidence.
- [ ] **#59** — *AppKit can expose a reduced hidden tile on the laptop during unplug*: run portrait and landscape cable trials with experimental resize-before-parking plus the `AEROGRID_OPERATOR_MOVE=1` negative control (confirming an operator-moved frame on the built-in display is preserved).
- [ ] **#58** — *Recovery undoes a user re-minimization while the daemon is suspended*: run the paired suspended crash control vs. user re-minimization test (`tests/e2e/macos/reminimize.py`) on three displays in disposable Aqua.
- [ ] **#13** — *Workspace assignments across primary display changes*: change the primary display during live management and verify persistent workspace assignments.
- [ ] **#15** — *Dock, menu bar and notch work areas across sleep*: move the Dock to a side, sleep/wake with a hidden workspace, restore settings, and confirm usable areas and workspace state.

### 2. Packaging, Permissions, Recovery & Lifecycle (P0–P3)
- [ ] **#25** — *Signing, notarization, upgrades and migration*: verify Developer ID signing, notarization, Gatekeeper on a clean account, upgrade/rollback, and Accessibility behavior on the final DMG.
- [ ] **#10** — *Incomplete AX enumeration, permission loss and identity reuse*: revoke and restore Accessibility mid-session on a disposable VM; exercise partial enumeration and PID/window-ID reuse.
- [ ] **#11** — *Journal exhaustion on a constrained volume*: verify user-facing error handling and journal preservation on a constrained test disk image (never fill the system volume).
- [ ] **#12** — *Delayed watchdog launch and daemon replacement*: delay the recovery app beyond timeout and test daemon replacement; check for duplicate restorers, orphans, and late parking.
- [ ] **#16** — *Intermittent shortcut registration after login*: test cold login registration and modifier chords repeatedly on physical displays.
- [ ] **#17** — *Real AeroSpace configs and reload rollback*: exercise real TOML configs, invalid reloads, and rollback across multiple displays.
- [ ] **#18** — *Focus after wake and manual Spaces transitions*: verify focus correctness after sleep/wake and manual macOS Spaces switches.
- [ ] **#19** — *Third-party apps, sheets and custom window chrome*: test real third-party apps, modal sheets, and non-standard title bars.
- [ ] **#20** — *Stale AX results and lifecycle churn*: stress rapid window open/close/focus churn with stale AX responses.
- [ ] **#21** — *AX thread affinity, permissions and teardown*: verify clean AX teardown and thread affinity on exit/restart.
- [ ] **#26** — *Repeat final Swift oracle and native recovery suites*: run the final release-candidate native suites (including three-display recovery from #51/#54) with at least 10 strict crash trials and verified cleanup.

### 3. Input, Gestures & UI Parity (P1–P2)
- [ ] **#61** — *Distinguish native Option tiling from a completed floating drag*: test `tests/e2e/macos/titlebar.py` with both modifier release orders (Option held through drop vs. released before mouse-up) on standard windows and browsers.
- [ ] **#39** — *Option title-bar drag with real browsers*: test plain drag, Option drag (releasing Option before mouse-up), resize, cross-screen drag, and tab merge/withdrawal with Chrome and Firefox.
- [ ] **#63** — *Menu bar workspace contrast and focus on physical displays*: inspect menu bar contrast and focus indicators across physical light/dark displays and scaling.
- [ ] **#313** — *First-launch Accessibility drag and handoff in disposable Aqua*: launch without Accessibility; verify secondary-display placement, Reduce Motion, drag/cancel/retry, timeout, `--no-ax-prompt`, and single daemon/watchdog handoff after grant.
- [ ] **#318** — *Workspace app badges in the live menu*: open two windows of one app and one of another on `E`, move one to `Z`, check ordering, duplicate counts, right-aligned icons, switching, and light/dark appearance.
- [ ] **#319** — *AppKit config saves and terminal handoff from the running tray*: test Save & Reload in form and raw TOML views, cancel, Open in `EDITOR`, and read-only blocking in disposable Aqua.
- [ ] **#321** — *Empty workspace grid during live menu tracking*: test physical hover (including Reduce Motion), keyboard traversal, click dismissal, disabled state, and partial rows after rebuild.

### 4. Performance, Endurance & Release Sign-Off (P3)
- [ ] **#22** — *Idle wakeups and private memory against release budgets*: run warmed-up, longer observation windows measuring wakeups and private memory directly.
- [ ] **#23** — *Hotkey, Brain and journal latency*: measure end-to-end latency on physical hardware under representative load.
- [ ] **#24** — *24-hour soak and audit release evidence*: run a full 24-hour soak and audit collected artifacts.
- [ ] **#27** — *Independent release review and daily-driver decision*: final sign-off once all P0–P3 evidence is attached.

---

## Linux — Shared, X11, GNOME & KDE Plasma (11 open issues)

### Prerequisites
- Physical desktop sessions for **X11**, **GNOME Wayland**, and **KDE Plasma 6 Wayland** (with two extended monitors at mixed DPI scales where supported).
- Disposable user profiles and clean Chromium/Firefox profiles.

### 1. Cross-Desktop Hardware, Packaging & Lifecycle (P0, P3)
- [ ] **#34** — *Distribution packaging and bridge installation*: test live install, upgrade (`v0.2.0` → current), session login, service opt-in, bridge activation, crash recovery, and rollback on Debian, Fedora, and Arch desktops.
- [ ] **#28** — *Mixed-DPI hotplug and crash recovery*: disconnect/reconnect secondary monitor, switch primary, and force-kill the daemon while disconnected on X11, GNOME, and Plasma; verify reachable windows, no duplicates, and unchanged controls.
- [ ] **#29** — *GTK, Qt, browser and IDE lifecycle on physical desktops*: exercise Firefox, Chromium, VS Code, and JetBrains dialogs, shortcuts, tab drags, remapping, and app stalls on real hardware.
- [ ] **#30** — *Lock, suspend, compositor and bridge restart*: test physical lock/unlock, suspend/resume (including X11 `login1` delivery from #283), compositor restart, and bridge reload on X11, GNOME, and Plasma.
- [ ] **#32** — *Release latency, memory and idle CPU*: capture uncontended release measurements (CLI p95, IPC/WAL p99, idle CPU, private memory) across X11, GNOME, and Plasma (consolidates #70, #147, #270).
- [ ] **#33** — *24-hour desktop endurance trials*: run complete 86,400-second private endurance runs through SIGKILL recovery on GNOME and KWin (consolidates #249, #290).

### 2. KDE Plasma 6 Wayland (3 open issues)
- [ ] **#38** — *Reliable Alt-at-move evidence for floating drags*: evaluate whether KWin 6 exposes event-bound Alt modifiers on `interactiveMoveResizeStarted` (currently parameterless) and verify Alt release/cancel behavior on native KWin.
- [ ] **#325** — *Grouped workspace menu in the live panel*: open two windows of one app and one of another; confirm app icon, count labels, multi-app submenu, active marker, one-click switching, and `Empty Workspaces`.
- [ ] **#326** — *Settings dialogs and Konsole handoff*: with KDialog and Konsole present, verify save/reload, cancel, quoted `EDITOR` flags, invalid/conflicting draft preservation, and read-only behavior.

### 3. GNOME Wayland (2 open issues)
- [ ] **#42** — *Alt move and abort on a live compositor*: verify plain swap, Alt-drag float (releasing Alt before drop), abort, and disabling the GNOME bridge mid-move on a live compositor.
- [ ] **#327** — *Occupied and empty workspace groups in Shell*: verify two windows of one app plus another app, one missing icon, occupied-to-empty movement, reconnect, read-only mode, Edit Config, external editor confirmation, and stale-save rejection in a real Shell panel.

---

## Windows (1 open issue — Paused)

- [ ] **#45** — *Paused: resume Windows backend milestones only after approval*: no physical testing scheduled until Windows backend work is explicitly resumed.

---

## Non-Device Open Issue (CI Observation)

- [ ] **#324** — *Measure hosted workflow savings and verify coverage after CI consolidation*: purely GitHub Actions billing/cache/coverage observation (no physical device required).
